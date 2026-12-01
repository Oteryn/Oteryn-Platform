//! Server-side browser sessions. Raw identifiers are never persisted or logged.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use oteryn_db::browser_cookie::{self, AUTH, Cookies, Credential, GUEST, LOGOUT};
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

pub use browser_cookie::PRIMARY as COOKIE_NAME;
const RESTART_COOKIE_NAME: &str = "__Host-oteryn_session_restart";

const NATIVE_COOKIE_PREFIX: &str = "__Host-oteryn_native_";

fn native_cookie_name(id: Uuid) -> String {
    format!("{NATIVE_COOKIE_PREFIX}{id}")
}

/// Native continuations are reachable only while OAuth and browser login are enabled.
pub fn native_login_enabled() -> bool {
    oteryn_identity::login::enabled() && oteryn_gameauth::oauth::Config::from_env().enabled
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
use browser_cookie::valid_token as valid_id;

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
    cookie_order: Option<Uuid>,
}
#[derive(Default)]
struct Inner {
    record: Option<Record>,
    cookie: Option<String>,
    clear_cookies: Vec<String>,
    native_cookie: Option<String>,
}
/// Request extension shared with the response middleware. Debug omits all bearer material.
#[derive(Clone)]
pub struct BrowserSession {
    pool: PgPool,
    config: SessionConfig,
    ip: Option<IpAddr>,
    agent: String,
    recovered: bool,
    legacy_restart: bool,
    incoming_cookies: HeaderMap,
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
            recovered: false,
            legacy_restart: false,
            agent: agent
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect(),
            incoming_cookies: HeaderMap::new(),
            inner: Arc::new(Mutex::new(Inner::default())),
        }
    }
    fn expire_cookie(&self, inner: &mut Inner, name: &str) {
        inner
            .clear_cookies
            .push(format!("{}; Max-Age=0", cookie(name, "")));
    }

    fn issue_cookie(&self, inner: &mut Inner, account: Option<Uuid>, id: &str, order: Uuid) {
        let prefix = if account.is_some() { AUTH } else { GUEST };
        inner.cookie = Some(cookie(&format!("{prefix}{order}"), id));
        // Remove only observed, superseded names. A response can never erase
        // a binding minted by a request whose response had not yet arrived.
        if let Ok(presented) = Cookies::parse(cookies(&self.incoming_cookies)) {
            for old in presented.ordered {
                if old.order < Some(order) && (account.is_some() || old.name.starts_with(GUEST)) {
                    self.expire_cookie(inner, old.name);
                }
            }
        }
    }

    fn expire_record(&self, inner: &mut Inner) {
        inner.cookie = None;
        if let Some(record) = inner.record.take() {
            let prefix = if record.account_id.is_some() {
                AUTH
            } else {
                GUEST
            };
            if let Some(order) = record.cookie_order {
                self.expire_cookie(inner, &format!("{prefix}{order}"));
                if record.account_id.is_some() {
                    // Keep the order of the revoked session so an older sign-in
                    // response arriving after sign-out cannot restore its cookie.
                    inner
                        .clear_cookies
                        .push(cookie(&format!("{LOGOUT}{order}"), "1"));
                }
            } else {
                let name = if self.legacy_restart {
                    RESTART_COOKIE_NAME
                } else {
                    COOKIE_NAME
                };
                self.expire_cookie(inner, name);
            }
        }
    }

    /// Called after a transaction has already revoked this request's session.
    pub async fn expire_revoked(&self) {
        self.expire_record(&mut *self.inner.lock().await);
    }

    async fn ensure(&self, inner: &mut Inner) -> Result<(), sqlx::Error> {
        if inner.record.is_some() {
            return Ok(());
        }
        let id = random_token()?;
        let csrf = random_token()?;
        let (session_id, order) = sqlx::query_as("INSERT INTO web_sessions (id_hash, csrf_token, ip, user_agent_summary, idle_expires_at, absolute_expires_at, cookie_order) VALUES ($1,$2,$3::text::inet,$4,now()+make_interval(secs=>$5),now()+make_interval(secs=>$6),uuidv7()) RETURNING session_id,cookie_order")
            .bind(hash(&id)).bind(&csrf).bind(self.ip.map(|ip| ip.to_string())).bind(&self.agent).bind(f64::from(self.config.idle_seconds)).bind(f64::from(self.config.absolute_seconds)).fetch_one(&self.pool).await?;
        self.issue_cookie(inner, None, &id, order);
        inner.record = Some(Record {
            session_id,
            id,
            csrf,
            account_id: None,
            cookie_order: Some(order),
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
    /// Store each validated request. A first visit or step-up uses a separate,
    /// short-lived proof so its response cannot replace the browser session cookie.
    pub(crate) async fn store_native_login(
        &self,
        id: Uuid,
        target: &str,
        step_up: Option<Uuid>,
    ) -> Result<(), sqlx::Error> {
        let mut inner = self.inner.lock().await;
        // The selector proof survives rotation of a live guest. First visits
        // and step-up use a separate guest row without changing the form cookie.
        let mut detached = Inner::default();
        let pending = if step_up.is_some() || inner.record.is_none() {
            &mut detached
        } else {
            &mut inner
        };
        self.ensure(pending).await?;
        let record = pending.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
        let proof = random_token()?;
        let attempt = serde_json::json!({
            "id": id, "target": target, "step_up": step_up,
            "proof": proof_digest(&proof),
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
        let session_id = record.session_id;
        inner.native_cookie = Some(native_cookie(id, session_id, &proof, 300));
        Ok(())
    }

    fn native_proof(&self, id: Uuid) -> Option<(Uuid, &str)> {
        let name = native_cookie_name(id);
        let value = cookie_value(&self.incoming_cookies, &name).ok()??;
        let (session_id, proof) = value.split_once('.')?;
        Some((Uuid::parse_str(session_id).ok()?, proof)).filter(|(_, raw)| valid_id(raw))
    }

    /// The proof is normally a five-minute OAuth cookie. A rendered signup
    /// form keeps it through the email verification window. The long lease
    /// applies on the server only after registration commits its binding.
    pub(crate) async fn retain_signup_proof(&self, selector: Uuid) {
        if let Some((row, proof)) = self.native_proof(selector) {
            self.inner.lock().await.native_cookie =
                Some(native_cookie(selector, row, proof, 86400));
        }
    }

    fn continuation_proofs(&self) -> Vec<Vec<u8>> {
        let mut unique = std::collections::HashMap::new();
        for (name, value) in cookies(&self.incoming_cookies) {
            if let Some(selector) = name
                .strip_prefix(NATIVE_COOKIE_PREFIX)
                .and_then(|suffix| Uuid::parse_str(suffix).ok())
                .filter(|id| native_cookie_name(*id) == name)
            {
                unique
                    .entry(selector)
                    .and_modify(|value| *value = None)
                    .or_insert(Some(value));
            }
        }
        let mut proofs: Vec<_> = unique
            .into_iter()
            .filter_map(|(selector, value)| {
                let (row, proof) = value?.split_once('.')?;
                let row = Uuid::parse_str(row).ok()?;
                valid_id(proof).then(|| native_proof_hash(selector, row, proof))
            })
            .collect();
        proofs.extend(self.legacy_primary_hash());
        proofs
    }

    fn legacy_primary_hash(&self) -> Option<Vec<u8>> {
        cookie_value(&self.incoming_cookies, COOKIE_NAME)
            .ok()
            .flatten()
            .filter(|token| valid_id(token))
            .map(hash)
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
        let proofs = self.continuation_proofs();
        if !proofs.is_empty() {
            let target = sqlx::query_scalar(
                "SELECT target FROM web_native_signup_continuations
                 WHERE selector=$1 AND proof_hash=ANY($2) AND expires_at>clock_timestamp() LIMIT 1",
            )
            .bind(id)
            .bind(proofs)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(target) = target {
                return Ok(Some(NativeLogin {
                    target,
                    step_up: None,
                }));
            }
        }
        let Some((session_id, proof)) = self.native_proof(id) else {
            // A pre-upgrade signup may already have rotated a fixed-name
            // cookie. A retired token can recover only its committed selector.
            let Some(legacy) = self.legacy_primary_hash() else {
                return Ok(None);
            };
            let target = sqlx::query_scalar(
                "SELECT attempt->>'target'
                 FROM web_retired_session_tokens r
                 JOIN web_sessions s USING (session_id),
                 jsonb_array_elements(s.data->'native_login_attempts') AS attempt
                 WHERE r.id_hash=$1 AND attempt->>'id'=$2 AND attempt->>'step_up' IS NULL
                   AND attempt->>'proof' IS NULL
                   AND s.account_id IS NULL AND s.idle_expires_at>clock_timestamp()
                   AND s.absolute_expires_at>clock_timestamp()
                   AND EXISTS (SELECT FROM jsonb_array_elements(s.data->'native_signups') signup
                               WHERE signup->>'target'=attempt->>'target')
                 LIMIT 1",
            )
            .bind(legacy)
            .bind(&id_text)
            .fetch_optional(&self.pool)
            .await?;
            return Ok(target.map(|target| NativeLogin {
                target,
                step_up: None,
            }));
        };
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
        native: Option<(Uuid, &str)>,
    ) -> Result<(), sqlx::Error> {
        let Some((selector, target)) = native else {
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
        .bind(&token_hash)
        .bind(account)
        .bind(target)
        .execute(&mut *conn)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
        if let Some((row, proof)) = self.native_proof(selector) {
            let proof_hash = native_proof_hash(selector, row, proof);
            let inserted = sqlx::query(
                "INSERT INTO web_native_signup_continuations(account_id,selector,proof_hash,target,expires_at)
                 SELECT $1,$2,$3,$4,clock_timestamp()+interval '24 hours'
                 WHERE EXISTS (
                    SELECT 1 FROM web_sessions, jsonb_array_elements(data->'native_login_attempts') AS attempt
                    WHERE session_id=$5 AND account_id IS NULL AND attempt->>'id'=$2::uuid::text
                      AND attempt->>'target'=$4 AND attempt->>'proof'=$6 AND attempt->>'step_up' IS NULL
                      AND ((attempt->>'proof_expires')::timestamptz>clock_timestamp() OR id_hash=$7)
                      AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
                 ) OR EXISTS (
                    SELECT 1 FROM web_native_signup_continuations
                    WHERE selector=$2 AND proof_hash=$3 AND target=$4 AND expires_at>clock_timestamp()
                 )",
            )
            .bind(account)
            .bind(selector)
            .bind(proof_hash)
            .bind(target)
            .bind(row)
            .bind(proof_digest(proof))
            .bind(token_hash)
            .execute(conn)
            .await?;
            if inserted.rows_affected() != 1 {
                return Err(sqlx::Error::RowNotFound);
            }
        } else {
            // A form rendered by the previous release had no separate proof.
            // Its exact session token can select this request, even after rotation.
            sqlx::query(
                "INSERT INTO web_native_signup_continuations(account_id,selector,proof_hash,target,expires_at)
                 VALUES ($1,$2,$3,$4,clock_timestamp()+interval '24 hours')",
            )
            .bind(account)
            .bind(selector)
            .bind(&token_hash)
            .bind(target)
            .execute(conn)
            .await?;
        }
        Ok(())
    }

    /// Record the verification outcome with activation. A retry can display
    /// the original selector without spending the email token a second time.
    pub(crate) async fn confirm_native_signup(
        &self,
        conn: &mut sqlx::PgConnection,
        account: Uuid,
        token_hash: &[u8],
    ) -> Result<Option<Uuid>, sqlx::Error> {
        if !native_login_enabled() {
            return Ok(None);
        }
        let allowed_browser = self.account_id().await.is_none_or(|owner| owner == account);
        let proofs = self.continuation_proofs();
        let proof_bound: Option<Option<Uuid>> = sqlx::query_scalar(
            "UPDATE web_native_signup_continuations c
             SET verification_hash=$2, expires_at=LEAST(c.expires_at,t.expires_at)
             FROM account_email_tokens t
             WHERE c.account_id=$1 AND c.expires_at>clock_timestamp()
               AND t.token_hash=$2 AND t.account_id=c.account_id AND t.purpose='verify_email'
             RETURNING CASE WHEN $4 AND c.proof_hash=ANY($3) THEN c.selector END",
        )
        .bind(account)
        .bind(token_hash)
        .bind(proofs)
        .bind(allowed_browser)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(selector) = proof_bound {
            return Ok(selector);
        }
        if !allowed_browser {
            return Ok(None);
        }
        let Some(legacy) = self.legacy_primary_hash() else {
            return Ok(None);
        };
        // Old rows have a committed account-to-target binding on the guest
        // session. Preserve it before verification retires that session.
        let attempt: Option<(String, String, OffsetDateTime)> = sqlx::query_as(
            "SELECT attempt->>'id',attempt->>'target',s.absolute_expires_at
             FROM web_sessions s,
                 jsonb_array_elements(s.data->'native_login_attempts') AS attempt,
                 jsonb_array_elements(s.data->'native_signups') AS signup
             WHERE signup->>'account'=$1::uuid::text AND signup->>'target'=attempt->>'target'
               AND attempt->>'id' IS NOT NULL AND attempt->>'step_up' IS NULL
               AND attempt->>'proof' IS NULL AND s.account_id IS NULL
               AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()
               AND (s.id_hash=$2 OR s.session_id=(SELECT session_id FROM web_retired_session_tokens WHERE id_hash=$2))
             LIMIT 1",
        )
        .bind(account)
        .bind(&legacy)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((selector, target, expires_at)) = attempt else {
            return Ok(None);
        };
        let Ok(selector) = Uuid::parse_str(&selector) else {
            return Ok(None);
        };
        if !oteryn_identity::login::authorize_return(&target) {
            return Ok(None);
        }
        sqlx::query_scalar(
            "INSERT INTO web_native_signup_continuations
                 (account_id,selector,proof_hash,target,expires_at,verification_hash)
             SELECT $1,$2,$3,$4,LEAST($5,t.expires_at),$6
             FROM account_email_tokens t
             WHERE t.token_hash=$6 AND t.account_id=$1 AND t.purpose='verify_email'
             ON CONFLICT (account_id) DO NOTHING
             RETURNING selector",
        )
        .bind(account)
        .bind(selector)
        .bind(legacy)
        .bind(target)
        .bind(expires_at)
        .bind(token_hash)
        .fetch_optional(conn)
        .await
    }

    // Used email tokens can be pruned by the worker after one minute. The
    // receipt already inherited the token's deadline in the activation transaction.
    pub(crate) async fn verified_native_signup(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<Uuid>, sqlx::Error> {
        let proofs = self.continuation_proofs();
        if !native_login_enabled() || proofs.is_empty() {
            return Ok(None);
        }
        sqlx::query_scalar(
            "SELECT c.selector FROM web_native_signup_continuations c
             JOIN accounts a ON a.id=c.account_id
             WHERE c.verification_hash=$1 AND c.proof_hash=ANY($2)
               AND c.expires_at>clock_timestamp()
               AND a.status='active' AND a.email_verified_at IS NOT NULL
               AND ($3::uuid IS NULL OR a.id=$3)",
        )
        .bind(token_hash)
        .bind(proofs)
        .bind(self.account_id().await)
        .fetch_optional(&self.pool)
        .await
    }

    pub async fn checked_native_login(&self, id: Uuid) -> Result<NativeLogin, StatusCode> {
        if !native_login_enabled() {
            return Err(StatusCode::BAD_REQUEST);
        }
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

fn native_cookie(selector: Uuid, row: Uuid, proof: &str, max_age: u32) -> String {
    format!(
        "{}; Max-Age={max_age}",
        cookie(&native_cookie_name(selector), &format!("{row}.{proof}"))
    )
}

fn native_proof_hash(selector: Uuid, row: Uuid, proof: &str) -> Vec<u8> {
    hash(&format!("{selector}.{row}.{proof}"))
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
    let order = sqlx::query_scalar(
        "UPDATE web_sessions SET id_hash=$2,csrf_token=$3,
             data=jsonb_strip_nulls(jsonb_build_object(
                 'native_login_attempts', data->'native_login_attempts',
                 'native_signups', data->'native_signups',
                 'oauth_return', COALESCE(data->>'oauth_return', $4::jsonb->>'mfa_native_return'),
                 'native_oauth_return', data->'native_oauth_return')) || $4,
             account_id=NULL, authorization_generation=NULL, sudo_until=NULL,
             updated_at=clock_timestamp()
         WHERE id_hash=$1 AND account_id IS NOT DISTINCT FROM $5
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp() RETURNING cookie_order",
    )
    .bind(hash(&record.id))
    .bind(hash(&id))
    .bind(&csrf)
    .bind(sqlx::types::Json(data))
    .bind(record.account_id)
    .fetch_one(&session.pool)
    .await?;
    inner.record = Some(Record {
        session_id: record.session_id,
        id: id.clone(),
        csrf,
        account_id: None,
        cookie_order: Some(order),
    });
    session.issue_cookie(&mut inner, None, &id, order);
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
    cookie_order: Uuid,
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
    let (data, order) = sqlx::query_as(
        "WITH previous AS (
             SELECT data FROM web_sessions
             WHERE id_hash=$1 AND account_id IS NULL AND data->>'mfa_pending'=$2
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
             FOR UPDATE
         )
         UPDATE web_sessions SET id_hash=$3, csrf_token=$4, account_id=$5,
             authorization_generation=(SELECT native_security_generation FROM accounts WHERE id=$5),
             sudo_until=NULL, data=(previous.data-'mfa_pending'-'identity.staff_return'-'mfa_native_return'-'mfa_return'-'mfa_return_source')
                 || jsonb_build_object('mfa_grant',$6::text),
             updated_at=clock_timestamp(), ip=$7::text::inet, user_agent_summary=$8
         FROM previous WHERE id_hash=$1 RETURNING previous.data,web_sessions.cookie_order",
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
            cookie_order: order,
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
    let order = sqlx::query_scalar("UPDATE web_sessions SET id_hash=$2,csrf_token=$3,sudo_until=$4,updated_at=clock_timestamp() WHERE id_hash=$1 AND account_id=$5 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp() RETURNING cookie_order")
        .bind(hash(&record.id)).bind(hash(&id)).bind(&csrf).bind(until).bind(account).fetch_one(&mut **tx).await?;
    Ok(CommittedRotation {
        session_id: record.session_id,
        id,
        csrf,
        account: Some(account),
        cookie_order: order,
    })
}
pub async fn apply_rotation(session: &BrowserSession, rotation: CommittedRotation) {
    let mut inner = session.inner.lock().await;
    session.issue_cookie(
        &mut inner,
        rotation.account,
        &rotation.id,
        rotation.cookie_order,
    );
    inner.record = Some(Record {
        session_id: rotation.session_id,
        id: rotation.id,
        csrf: rotation.csrf,
        account_id: rotation.account,
        cookie_order: Some(rotation.cookie_order),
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
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, sqlx::Error> {
    let mut inner = session.inner.lock().await;
    let Some(record) = &inner.record else {
        return Ok(None);
    };
    if record.account_id.is_some_and(|id| id != verified_account) {
        return Ok(None);
    }
    let deleted = sqlx::query_scalar::<_, sqlx::types::Json<serde_json::Map<String, serde_json::Value>>>(
        "DELETE FROM web_sessions WHERE id_hash=$1 AND (account_id IS NULL OR account_id=$2)
         RETURNING CASE WHEN account_id IS NULL THEN data
             ELSE jsonb_strip_nulls(jsonb_build_object('referral.code', data->'referral.code')) END",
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
    if record.account_id.is_some() {
        session.expire_record(&mut inner);
    } else {
        inner.record = None;
    }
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
        session.expire_record(&mut inner);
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
    let order = if let PrivilegeChange::AuthorizedLogin(_, generation) = change {
        sqlx::query_scalar("UPDATE web_sessions SET id_hash=$2,csrf_token=$3,account_id=$4,sudo_until=$5,authorization_generation=$6,updated_at=clock_timestamp(),ip=$7::text::inet,user_agent_summary=$8 WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp() RETURNING cookie_order")
            .bind(hash(&previous_id)).bind(hash(&id)).bind(&csrf).bind(account).bind(sudo).bind(generation).bind(session.ip.map(|ip| ip.to_string())).bind(&session.agent).fetch_one(&mut *tx).await?
    } else {
        sqlx::query_scalar("UPDATE web_sessions SET id_hash=$2, csrf_token=$3, account_id=$4, sudo_until=$5, updated_at=now() WHERE id_hash=$1 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp() RETURNING cookie_order")
        .bind(hash(&previous_id)).bind(hash(&id)).bind(&csrf).bind(account).bind(sudo).fetch_one(&mut *tx).await?
    };
    tx.commit().await?;
    session.issue_cookie(&mut inner, account, &id, order);
    inner.record = Some(Record {
        session_id,
        id,
        csrf,
        account_id: account,
        cookie_order: Some(order),
    });
    Ok(())
}
fn cookie(name: &str, id: &str) -> String {
    format!("{name}={id}; Secure; HttpOnly; SameSite=Lax; Path=/")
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
    let stale_cookie_must_not_rotate = !refresh
        && Cookies::parse(cookies(request.headers())).is_ok_and(|cookies| cookies.supplied());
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
            if session.recovered
                && !response
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| {
                        value
                            .split(',')
                            .any(|directive| directive.trim() == "no-store")
                    })
            {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-store"),
                );
            }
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
                .chain(std::mem::take(&mut inner.clear_cookies))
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
    let presented = Cookies::parse(cookies(request.headers())).map_err(|_| invalid_cookie())?;
    let mut record = None;
    if let Some(credential) = presented.authenticated() {
        record = lookup_record(
            layer,
            credential,
            refresh,
            (credential.order.is_some() || presented.guest.is_some()).then_some(true),
        )
        .await?;
    }
    let guest = presented.guest.filter(|guest| {
        guest.order
            > presented
                .auth
                .and_then(|auth| auth.order)
                .max(presented.logout)
    });
    // A live authenticated cookie always takes precedence over guest responses.
    if record
        .as_ref()
        .is_none_or(|record| record.account_id.is_none())
        && let Some(guest) = guest
    {
        record = lookup_record(layer, guest, refresh, Some(false)).await?;
    } else if record.is_none()
        && presented.auth.is_none()
        && presented.logout.is_none()
        && let Some(primary) = presented.legacy
        && let Some(id) = restart_cookie_id(request.headers(), &proof_digest(primary.raw))?
    {
        session.legacy_restart = true;
        record = lookup_record(
            layer,
            Credential {
                name: RESTART_COOKIE_NAME,
                raw: id,
                order: None,
            },
            refresh,
            Some(false),
        )
        .await?;
    }
    session.recovered =
        presented.supplied() && record.as_ref().is_none_or(|r| r.account_id.is_none());
    session.inner.lock().await.record = record;
    Ok(session)
}

async fn lookup_record(
    layer: &SessionLayer,
    credential: Credential<'_>,
    refresh: bool,
    authenticated: Option<bool>,
) -> Result<Option<Record>, sqlx::Error> {
    let row: Option<(Uuid, String, Option<Uuid>)> = if refresh {
        sqlx::query_as(
            "UPDATE web_sessions SET last_seen_at=now(), updated_at=now(),
                idle_expires_at=LEAST(absolute_expires_at,now()+make_interval(secs=>$2))
             WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
                AND absolute_expires_at>clock_timestamp()
                AND ($3::bool IS NULL OR (account_id IS NOT NULL)=$3)
                AND ($3 IS DISTINCT FROM false OR sudo_until IS NULL)
                AND ($4::uuid IS NULL OR cookie_order=$4)
             RETURNING session_id,csrf_token,account_id",
        )
        .bind(hash(credential.raw))
        .bind(f64::from(layer.config.idle_seconds))
        .bind(authenticated)
        .bind(credential.order)
        .fetch_optional(&layer.pool)
        .await?
    } else {
        sqlx::query_as(
            "SELECT session_id,csrf_token,account_id FROM web_sessions
             WHERE id_hash=$1 AND idle_expires_at>clock_timestamp()
                AND absolute_expires_at>clock_timestamp()
                AND ($2::bool IS NULL OR (account_id IS NOT NULL)=$2)
                AND ($2 IS DISTINCT FROM false OR sudo_until IS NULL)
                AND ($3::uuid IS NULL OR cookie_order=$3)",
        )
        .bind(hash(credential.raw))
        .bind(authenticated)
        .bind(credential.order)
        .fetch_optional(&layer.pool)
        .await?
    };
    Ok(row.map(|(session_id, csrf, account_id)| Record {
        session_id,
        id: credential.raw.into(),
        csrf,
        account_id,
        cookie_order: credential.order,
    }))
}

fn cookies(headers: &HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    browser_cookie::pairs(
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()),
    )
}

/// Select the cookie used by independently mounted authenticated routes.
pub fn authenticated_cookie(headers: &HeaderMap) -> Option<Credential<'_>> {
    if headers
        .get_all(header::COOKIE)
        .iter()
        .any(|value| value.to_str().is_err())
    {
        return None;
    }
    Cookies::parse(cookies(headers)).ok()?.authenticated()
}

fn restart_cookie_id<'a>(
    headers: &'a HeaderMap,
    primary: &str,
) -> Result<Option<&'a str>, sqlx::Error> {
    let Some(value) = cookie_value(headers, RESTART_COOKIE_NAME)? else {
        return Ok(None);
    };
    let (scope, id) = value.split_once('.').ok_or_else(invalid_cookie)?;
    if !valid_id(scope) || !valid_id(id) {
        return Err(invalid_cookie());
    }
    Ok((scope == primary).then_some(id))
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, sqlx::Error> {
    let mut values = cookies(headers)
        .filter(|(key, _)| *key == name)
        .map(|(_, value)| value);
    let value = values.next();
    if values.next().is_some() {
        return Err(invalid_cookie());
    }
    Ok(value)
}

fn invalid_cookie() -> sqlx::Error {
    sqlx::Error::Protocol("invalid session cookie".into())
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
    let presented = Cookies::parse(cookies(request.headers())).map_err(|_| invalid_cookie())?;
    let Some(credential) = presented.authenticated() else {
        return Ok(None);
    };
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT account_id,csrf_token FROM web_sessions WHERE id_hash=$1
         AND account_id IS NOT NULL AND idle_expires_at>clock_timestamp()
         AND absolute_expires_at>clock_timestamp() AND ($2::uuid IS NULL OR cookie_order=$2)",
    )
    .bind(hash(credential.raw))
    .bind(credential.order)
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
                "DELETE FROM web_native_signup_continuations WHERE account_id IN (
                     SELECT account_id FROM web_native_signup_continuations
                     WHERE expires_at<=$1 LIMIT 1000 FOR UPDATE SKIP LOCKED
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
