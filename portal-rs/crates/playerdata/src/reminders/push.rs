//! Browser consent and reference-only delivery for scoped reminders.
use super::{Authority, Channel, Delivery, Intent, Kind, Reminders, eligible};
use crate::dashboard::{Flags, Result, denied};
use askama::Template;
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::Full;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use oteryn_web::session::{self, BrowserSession, SessionLayer};
use serde::Deserialize;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;
use web_push::{
    ContentEncoding, PartialVapidSignatureBuilder, SubscriptionInfo, VapidSignatureBuilder,
    WebPushMessageBuilder, request_builder,
};

type HttpResult<T> = std::result::Result<T, StatusCode>;

/// Defaults shared by the owner page and the reminder worker.
pub fn configured_flags() -> Flags {
    let journal_enabled = std::env::var("OTERYN_JOURNAL_REPORTS_ENABLED").as_deref() == Ok("true");
    Flags {
        reminders: journal_enabled,
        web_push: journal_enabled,
        ..Flags::default()
    }
}

fn enabled(flags: Flags) -> bool {
    flags.reminders && flags.web_push
}

pub fn router(pool: PgPool) -> Router {
    let flags = configured_flags();
    match WebPushTransport::configured() {
        Ok(Some(transport)) => browser_router(
            pool,
            flags,
            &transport.contact,
            URL_SAFE_NO_PAD.encode(transport.key.get_public_key()),
        ),
        _ => Router::new(),
    }
}

#[derive(Clone)]
struct BrowserState {
    pool: PgPool,
    public_key: String,
}

fn browser_router(pool: PgPool, flags: Flags, origin: &str, public_key: String) -> Router {
    if !enabled(flags) {
        return Router::new();
    }
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = vec![origin.into()];
    let settings = Router::new()
        .route(
            "/{lang}/account/journal/reminders",
            get(page).post(subscribe).delete(revoke),
        )
        .layer(DefaultBodyLimit::max(4096))
        .route_layer(middleware::from_fn_with_state(
            sessions,
            session::middleware,
        ))
        .with_state(BrowserState { pool, public_key });
    settings
        .route("/journal-reminders/worker.js", get(worker))
        .layer(middleware::from_fn(private))
}

async fn private(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; script-src 'self'; worker-src 'self'; connect-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'",
    ));
    response
}

async fn worker() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../../../../static/journal-reminders-sw.js"),
    )
}

#[derive(Template)]
#[template(
    ext = "html",
    source = r#"
<!doctype html>
<html lang="{{ lang }}"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{{ title }}</title></head>
<body><main id="journal-reminders" data-csrf="{{ csrf }}" data-key="{{ public_key }}">
<h1>{{ title }}</h1>
<button type="button" id="push-enable">{{ enable }}</button>
<button type="button" id="push-revoke">{{ revoke }}</button>
<p id="push-status" role="status"></p>
<script type="module" src="/static/js/journal-reminders.js"></script>
</main></body></html>
"#
)]
struct Settings<'a> {
    lang: &'a str,
    title: &'static str,
    enable: &'static str,
    revoke: &'static str,
    csrf: String,
    public_key: &'a str,
}

async fn owner(state: &BrowserState, session: &BrowserSession, lang: &str) -> HttpResult<Uuid> {
    if !matches!(lang, "pl" | "en") {
        return Err(StatusCode::NOT_FOUND);
    }
    let owner = session.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let active = sqlx::query_scalar::<_, bool>(
        "SELECT status='active' AND email_verified_at IS NOT NULL FROM accounts WHERE id=$1",
    )
    .bind(owner)
    .fetch_optional(&state.pool)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    match active {
        Some(true) => Ok(owner),
        _ => Err(StatusCode::FORBIDDEN),
    }
}

async fn page(
    Path(lang): Path<String>,
    State(state): State<BrowserState>,
    Extension(session): Extension<BrowserSession>,
) -> HttpResult<Html<String>> {
    owner(&state, &session, &lang).await?;
    let (title, enable, revoke) = if lang == "pl" {
        (
            "Przypomnienia dziennika",
            "Włącz powiadomienia",
            "Wyłącz powiadomienia",
        )
    } else {
        (
            "Journal reminders",
            "Enable browser reminders",
            "Revoke browser reminders",
        )
    };
    let csrf = session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Settings {
        lang: &lang,
        title,
        enable,
        revoke,
        csrf,
        public_key: &state.public_key,
    }
    .render()
    .map(Html)
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    endpoint: String,
    keys: Keys,
    #[serde(rename = "expirationTime")]
    expires_at_ms: Option<i64>,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription").finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Keys {
    p256dh: String,
    auth: String,
}

fn endpoint_allowed(endpoint: &str) -> bool {
    // Only the push resources of known providers can become egress targets.
    [
        "https://fcm.googleapis.com/fcm/send/",
        "https://fcm.googleapis.com/wp/",
        "https://updates.push.services.mozilla.com/wpush/v1/",
        "https://updates.push.services.mozilla.com/wpush/v2/",
        "https://web.push.apple.com/",
    ]
    .iter()
    .any(|prefix| {
        endpoint.strip_prefix(prefix).is_some_and(|token| {
            !token.is_empty()
                && token.len() <= 2048
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_:=".contains(&byte))
        })
    })
}

async fn subscribe(
    Path(lang): Path<String>,
    State(state): State<BrowserState>,
    Extension(session): Extension<BrowserSession>,
    Json(subscription): Json<Subscription>,
) -> HttpResult<StatusCode> {
    let owner = owner(&state, &session, &lang).await?;
    let valid_key = URL_SAFE_NO_PAD
        .decode(&subscription.keys.p256dh)
        .is_ok_and(|bytes| {
            bytes.len() == 65 && bytes[0] == 4 && p256::PublicKey::from_sec1_bytes(&bytes).is_ok()
        });
    if !endpoint_allowed(&subscription.endpoint)
        || !valid_key
        || !URL_SAFE_NO_PAD
            .decode(&subscription.keys.auth)
            .is_ok_and(|bytes| bytes.len() == 16)
        || subscription
            .expires_at_ms
            .is_some_and(|ms| now_ms().is_ok_and(|now| ms <= now))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let changed = sqlx::query_scalar::<_, bool>(
        "WITH owner AS (
             SELECT id FROM accounts WHERE id=$2 AND status='active' AND email_verified_at IS NOT NULL
             FOR SHARE
         ), opt_in AS (
         INSERT INTO pd_journal_push_subscriptions(id,account_id,endpoint,p256dh,auth,expires_at_ms)
         SELECT $1,id,$3,$4,$5,$6 FROM owner
         ON CONFLICT(account_id) DO UPDATE SET id=EXCLUDED.id, endpoint=EXCLUDED.endpoint,
           p256dh=EXCLUDED.p256dh, auth=EXCLUDED.auth, expires_at_ms=EXCLUDED.expires_at_ms,
           consented_at=statement_timestamp()
         WHERE ROW(pd_journal_push_subscriptions.endpoint,pd_journal_push_subscriptions.p256dh,
                   pd_journal_push_subscriptions.auth,pd_journal_push_subscriptions.expires_at_ms)
            IS DISTINCT FROM ROW(EXCLUDED.endpoint,EXCLUDED.p256dh,EXCLUDED.auth,EXCLUDED.expires_at_ms)
         ) SELECT EXISTS(SELECT FROM owner)",
    )
    .bind(Uuid::now_v7()).bind(owner).bind(subscription.endpoint)
    .bind(subscription.keys.p256dh).bind(subscription.keys.auth).bind(subscription.expires_at_ms)
    .fetch_one(&state.pool).await;
    match changed {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::FORBIDDEN),
        Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {
            Err(StatusCode::FORBIDDEN)
        }
        Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revocation {
    endpoint: Option<String>,
}

async fn revoke(
    Path(lang): Path<String>,
    State(state): State<BrowserState>,
    Extension(session): Extension<BrowserSession>,
    Json(revocation): Json<Revocation>,
) -> HttpResult<StatusCode> {
    let owner = owner(&state, &session, &lang).await?;
    if revocation
        .endpoint
        .as_deref()
        .is_some_and(|endpoint| !endpoint_allowed(endpoint))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let permitted: bool = sqlx::query_scalar(
        "WITH removed AS (
             DELETE FROM pd_journal_push_subscriptions
             WHERE account_id=$1 AND ($2::text IS NULL OR endpoint=$2)
             RETURNING id
         )
         SELECT EXISTS (SELECT FROM removed) OR NOT EXISTS (
             SELECT FROM pd_journal_push_subscriptions WHERE endpoint=$2
         )",
    )
    .bind(owner)
    .bind(revocation.endpoint)
    .fetch_one(&state.pool)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if permitted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

fn now_ms() -> Result<i64> {
    Ok(i64::try_from(
        time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000,
    )?)
}

/// B14 uses this adapter with the existing checked, transactional reminder dispatch.
#[derive(Debug)]
pub struct PushDelivery;

impl Delivery for PushDelivery {
    fn enqueue<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        id: Uuid,
        intent: &'a Intent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if !matches!(intent.channel, Channel::WebPush) {
                return Err(denied());
            }
            sqlx::query(
                "INSERT INTO pd_journal_push_queue(intent_id,subscription_id)
                 SELECT r.id,s.id FROM pd_scoped_reminders r
                 JOIN pd_journal_push_subscriptions s ON s.account_id=r.account_id
                 WHERE r.id=$1 AND r.account_id=$2 AND r.channel='web_push'
                   AND s.consented_at<=r.created_at
                   AND (s.expires_at_ms IS NULL OR s.expires_at_ms>EXTRACT(EPOCH FROM clock_timestamp())*1000)
                 ON CONFLICT(intent_id) DO NOTHING",
            )
            .bind(id).bind(intent.owner).execute(&mut **tx).await?;
            Ok(())
        })
    }
}

#[derive(sqlx::FromRow)]
struct Job {
    intent_id: Uuid,
    subscription_id: Uuid,
    account_id: Uuid,
    character_id: Option<Uuid>,
    kind: String,
    entity_key: String,
    cut: Option<sqlx::types::Json<crate::dashboard::Cut>>,
    due_at_ms: i64,
}

/// Takes one work item. A successful claim permits one transport attempt. A timeout
/// or crash after the claim can lose a reminder, but cannot cause a duplicate send.
pub async fn deliver_next(
    reminders: &Reminders,
    authority: &dyn Authority,
    transport: &dyn Transport,
) -> Result<bool> {
    if !enabled(reminders.flags) {
        return Ok(false);
    }
    let mut tx = reminders.pool.begin().await?;
    let job = sqlx::query_as::<_, Job>(
        "WITH claim AS (
             UPDATE pd_journal_push_queue SET claimed=true
             WHERE intent_id=(SELECT intent_id FROM pd_journal_push_queue
                              WHERE NOT claimed ORDER BY intent_id FOR UPDATE SKIP LOCKED LIMIT 1)
             RETURNING intent_id,subscription_id
         )
         SELECT r.id AS intent_id,c.subscription_id,r.account_id,r.character_id,
                r.kind,r.entity_key,r.cut,r.due_at_ms
         FROM claim c
         JOIN pd_scoped_reminders r ON r.id=c.intent_id
         WHERE r.channel='web_push' AND r.state='delivered'",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(job) = job else {
        tx.commit().await?;
        return Ok(false);
    };
    let intent = Intent {
        owner: job.account_id,
        character: job.character_id,
        cut: job.cut.map(|cut| cut.0),
        kind: match job.kind.as_str() {
            "rent" => Kind::Rent,
            "premium" => Kind::Premium,
            "boss" => Kind::Boss,
            "stamina" => Kind::Stamina,
            "bazaar" => Kind::Bazaar,
            _ => return Err(denied()),
        },
        entity: job.entity_key,
        channel: Channel::WebPush,
        due_at_ms: job.due_at_ms,
    };
    let now: i64 =
        sqlx::query_scalar("SELECT floor(EXTRACT(EPOCH FROM clock_timestamp())*1000)::bigint")
            .fetch_one(&mut *tx)
            .await?;
    if now < intent.due_at_ms || !eligible(reminders.flags, &intent, authority, now)? {
        tx.commit().await?;
        return Ok(false);
    }
    // Recheck the binding and account at the last database read before handoff.
    // Lock the rows through claim commit so revocation and claim have a defined order.
    let destination = sqlx::query_as::<_, (String, String, String, Option<i64>)>(
        "SELECT s.endpoint,s.p256dh,s.auth,s.expires_at_ms
         FROM pd_journal_push_subscriptions s JOIN accounts a ON a.id=s.account_id
         WHERE s.id=$1 AND s.account_id=$2 AND a.status='active' AND a.email_verified_at IS NOT NULL
           AND (s.expires_at_ms IS NULL OR s.expires_at_ms>EXTRACT(EPOCH FROM clock_timestamp())*1000)
         FOR SHARE OF s,a",
    )
    .bind(job.subscription_id).bind(intent.owner).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    let Some((endpoint, p256dh, auth, expires_at_ms)) = destination else {
        return Ok(false);
    };
    let subscription = Subscription {
        endpoint,
        keys: Keys { p256dh, auth },
        expires_at_ms,
    };
    match transport.send(&subscription, job.intent_id).await? {
        SendOutcome::Sent => Ok(true),
        SendOutcome::Expired => {
            sqlx::query("DELETE FROM pd_journal_push_subscriptions WHERE id=$1 AND account_id=$2")
                .bind(job.subscription_id)
                .bind(intent.owner)
                .execute(&reminders.pool)
                .await?;
            Ok(false)
        }
    }
}

#[derive(Debug)]
pub enum SendOutcome {
    Sent,
    Expired,
}

#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn send(&self, subscription: &Subscription, reference: Uuid) -> Result<SendOutcome>;
}

/// Browser Push API transport. Endpoints and authentication headers are kept out of logs.
pub struct WebPushTransport {
    key: PartialVapidSignatureBuilder,
    contact: String,
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
}

impl std::fmt::Debug for WebPushTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebPushTransport").finish_non_exhaustive()
    }
}

impl WebPushTransport {
    pub fn configured() -> Result<Option<Self>> {
        if !enabled(configured_flags()) {
            return Ok(None);
        }
        let invalid = || "journal push configuration unavailable";
        let contact = std::env::var("OTERYN_PUBLIC_ORIGIN").map_err(|_| invalid())?;
        let origin = url::Url::parse(&contact).map_err(|_| invalid())?;
        if origin.scheme() != "https" || origin.origin().ascii_serialization() != contact {
            return Err(invalid().into());
        }
        let private_key =
            std::env::var("OTERYN_JOURNAL_PUSH_VAPID_PRIVATE_KEY").map_err(|_| invalid())?;
        let key = VapidSignatureBuilder::from_base64_no_sub(&private_key).map_err(|_| invalid())?;
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::ring::default_provider())
            .map_err(|_| invalid())?
            .https_only()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new())
            .retry_canceled_requests(false)
            .build(connector);
        Ok(Some(Self {
            key,
            contact,
            client,
        }))
    }
}

#[async_trait::async_trait]
impl Transport for WebPushTransport {
    async fn send(&self, subscription: &Subscription, reference: Uuid) -> Result<SendOutcome> {
        let failure = || "journal push transport failed";
        let outbound = push_request(&self.key, &self.contact, subscription, reference)?;
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.client.request(outbound),
        )
        .await
        .map_err(|_| failure())?
        .map_err(|_| failure())?;
        match response.status() {
            status if status.is_success() => Ok(SendOutcome::Sent),
            StatusCode::GONE | StatusCode::NOT_FOUND => Ok(SendOutcome::Expired),
            _ => Err(failure().into()),
        }
    }
}

fn push_request(
    key: &PartialVapidSignatureBuilder,
    contact: &str,
    subscription: &Subscription,
    reference: Uuid,
) -> Result<axum::http::Request<Full<Bytes>>> {
    let failure = || "journal push transport failed";
    if !endpoint_allowed(&subscription.endpoint) {
        return Err(failure().into());
    }
    let info = SubscriptionInfo::new(
        &subscription.endpoint,
        &subscription.keys.p256dh,
        &subscription.keys.auth,
    );
    let mut signature = key.clone().add_sub_info(&info);
    signature.add_claim("sub", contact);
    let mut message = WebPushMessageBuilder::new(&info);
    message.set_vapid_signature(signature.build().map_err(|_| failure())?);
    message.set_ttl(0);
    let reference = reference.to_string();
    message.set_payload(ContentEncoding::Aes128Gcm, reference.as_bytes());
    let request = request_builder::build_request::<Bytes>(message.build().map_err(|_| failure())?);
    // web-push uses http 0.2. Transfer only the validated URI and constructed headers
    // to the existing Hyper generation, without redirect handling or request logging.
    let mut outbound = axum::http::Request::post(request.uri().to_string());
    for (name, value) in request.headers() {
        outbound = outbound.header(name.as_str(), value.as_bytes());
    }
    let mut outbound = outbound
        .body(Full::new(request.into_body()))
        .map_err(|_| failure())?;
    if let Some(value) = outbound.headers_mut().get_mut(header::AUTHORIZATION) {
        value.set_sensitive(true);
    }
    Ok(outbound)
}

#[cfg(test)]
#[path = "push_tests.rs"]
mod tests;
