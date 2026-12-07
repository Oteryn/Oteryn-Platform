//! Browser consent and reference-only delivery for scoped reminders.
use super::{Authority, Channel, Delivery, Intent, Kind, Reminders, eligible};
use crate::dashboard::{Flags, Result, denied};
use askama::Template;
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::future::join_all;
use http_body_util::Full;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use oteryn_web::session::{self, BrowserSession, SessionLayer};
use serde::Deserialize;
use sqlx::{PgPool, Postgres, Transaction};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, SystemTime},
};
use uuid::Uuid;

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

/// The composition root supplies a transport only when reminder delivery is running.
pub fn router(pool: PgPool, delivery: Option<&WebPushTransport>) -> Router {
    let Ok(Some(configured)) = WebPushTransport::configured() else {
        return Router::new();
    };
    browser_router(
        pool,
        configured_flags(),
        &configured.contact,
        delivery.map(|transport| URL_SAFE_NO_PAD.encode(transport.key.public_key())),
    )
}

#[derive(Clone)]
struct BrowserState {
    pool: PgPool,
    public_key: Option<String>,
}

fn browser_router(pool: PgPool, flags: Flags, origin: &str, public_key: Option<String>) -> Router {
    if !enabled(flags) {
        return Router::new();
    }
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = vec![origin.into()];
    let delivery_available = public_key.is_some();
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
    let settings = if delivery_available {
        settings.route("/journal-reminders/worker.js", get(worker))
    } else {
        settings
    };
    settings.layer(middleware::from_fn(private))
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
        include_str!("../../static/journal-reminders-sw.js"),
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
{% if !public_key.is_empty() %}<button type="button" id="push-enable">{{ enable }}</button>
{% else %}<p>{{ unavailable }}</p>{% endif %}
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
    unavailable: &'static str,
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
    let (title, enable, revoke, unavailable) = if lang == "pl" {
        (
            "Przypomnienia dziennika",
            "Włącz powiadomienia o kończących się aukcjach",
            "Wyłącz powiadomienia",
            "Wysyłka powiadomień w przeglądarce jest niedostępna.",
        )
    } else {
        (
            "Journal reminders",
            "Enable browser reminders for ending Bazaar auctions",
            "Revoke browser reminders",
            "Browser reminder delivery is unavailable.",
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
        unavailable,
        public_key: state.public_key.as_deref().unwrap_or_default(),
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
    #[serde(default)]
    bazaar: bool,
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
    if state.public_key.is_none() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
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
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let changed = sqlx::query_scalar::<_, bool>(
        "WITH owner AS (
             SELECT id FROM accounts WHERE id=$2 AND status='active' AND email_verified_at IS NOT NULL
             FOR NO KEY UPDATE
         ), binding AS (
         INSERT INTO pd_journal_push_subscriptions(id,account_id,endpoint,p256dh,auth,expires_at_ms)
         SELECT $1,id,$3,$4,$5,$6 FROM owner
         ON CONFLICT(account_id) DO UPDATE SET id=EXCLUDED.id, endpoint=EXCLUDED.endpoint,
           p256dh=EXCLUDED.p256dh, auth=EXCLUDED.auth, expires_at_ms=EXCLUDED.expires_at_ms,
           consented_at=statement_timestamp()
         WHERE ROW(pd_journal_push_subscriptions.endpoint,pd_journal_push_subscriptions.p256dh,
                   pd_journal_push_subscriptions.auth,pd_journal_push_subscriptions.expires_at_ms)
            IS DISTINCT FROM ROW(EXCLUDED.endpoint,EXCLUDED.p256dh,EXCLUDED.auth,EXCLUDED.expires_at_ms)
         ), bazaar_consent AS (
             INSERT INTO pd_journal_reminder_preferences(account_id,kind,channel,enabled)
             SELECT id,'bazaar','web_push',true FROM owner WHERE $7
             ON CONFLICT(account_id,kind,channel) DO UPDATE
             SET enabled=true, consent_revision=EXCLUDED.consent_revision, updated_at=EXCLUDED.updated_at
             WHERE NOT pd_journal_reminder_preferences.enabled
         ) SELECT EXISTS(SELECT FROM owner)",
    )
    .bind(Uuid::now_v7()).bind(owner).bind(subscription.endpoint)
    .bind(subscription.keys.p256dh).bind(subscription.keys.auth).bind(subscription.expires_at_ms)
    .bind(subscription.bazaar)
    .fetch_one(&mut *tx).await;
    match changed {
        Ok(true) => commit_consent_change(tx, &session).await,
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
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let permitted: bool = sqlx::query_scalar(
        "WITH owner AS (
             SELECT id FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL
             FOR NO KEY UPDATE
         ), removed AS (
             DELETE FROM pd_journal_push_subscriptions USING owner
             WHERE account_id=owner.id AND ($2::text IS NULL OR endpoint=$2)
             RETURNING account_id
         ), opt_out AS (
             UPDATE pd_journal_reminder_preferences
             SET enabled=false, consent_revision=uuidv7(), updated_at=clock_timestamp()
             WHERE account_id IN (SELECT id FROM owner
                                  WHERE $2 IS NULL OR EXISTS (SELECT FROM removed))
               AND kind='bazaar' AND channel='web_push' AND enabled
         )
         SELECT EXISTS (SELECT FROM owner) AND (
             EXISTS (SELECT FROM removed) OR NOT EXISTS (
                 SELECT FROM pd_journal_push_subscriptions WHERE endpoint=$2
             )
         )",
    )
    .bind(owner)
    .bind(revocation.endpoint)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if permitted {
        commit_consent_change(tx, &session).await
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

async fn commit_consent_change(
    mut tx: Transaction<'_, Postgres>,
    session: &BrowserSession,
) -> HttpResult<StatusCode> {
    if !session
        .live_in(&mut tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Err(StatusCode::FORBIDDEN);
    }
    tx.commit()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(StatusCode::NO_CONTENT)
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

#[derive(Clone, sqlx::FromRow)]
struct Job {
    intent_id: Uuid,
    subscription_id: Uuid,
    account_id: Uuid,
    character_id: Option<Uuid>,
    kind: String,
    entity_key: String,
    cut: Option<sqlx::types::Json<crate::dashboard::Cut>>,
    due_at_ms: i64,
    attempts: i32,
    consent_revision: Option<Uuid>,
}

/// Takes one work item using the caller's reminder authority.
pub async fn deliver_next(
    reminders: &Reminders,
    authority: &dyn Authority,
    transport: &dyn Transport,
) -> Result<bool> {
    Ok(deliver_one(reminders, Source::Journal(authority), transport).await? == Some(true))
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Journal(&'a dyn Authority),
    Bazaar(&'a (dyn Fn() -> Result<bool> + Sync)),
}

impl Source<'_> {
    fn current(self) -> Result<bool> {
        match self {
            Self::Journal(_) => Ok(true),
            Self::Bazaar(current) => current(),
        }
    }
}

// The outer worker cancels delivery at 30 seconds. Leave time for an
// in-flight claim and its existing five-second provider request to finish.
const CLAIM_WINDOW: Duration = Duration::from_secs(15);
const PARALLEL_DELIVERIES: usize = 16;
const DELIVERY_BATCH: usize = 64;

/// A bounded worker tick for the Bazaar deadline source.
pub async fn dispatch_due(
    reminders: &Reminders,
    transport: &dyn Transport,
    authority_current: &(dyn Fn() -> Result<bool> + Sync),
) -> Result<()> {
    let source = Source::Bazaar(authority_current);
    if !enabled(reminders.flags) || !source.current()? {
        return Ok(());
    }

    let claim_deadline = tokio::time::Instant::now() + CLAIM_WINDOW;
    // Drain existing jobs even if producing another batch fails.
    let scheduled = reminders.schedule_bazaar(Channel::WebPush).await;
    if !source.current()? {
        return scheduled.map(|_| ());
    }
    let jobs = due_jobs(reminders, source, i64::try_from(DELIVERY_BATCH)?).await?;
    let next = AtomicUsize::new(0);
    let failures = drain_tick(
        || async {
            let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) else {
                return Ok(None);
            };
            if !source.current()? {
                return Ok(None);
            }
            // A concurrent consumer can win this job's claim. Only an
            // exhausted batch should stop this lane from taking another job.
            Ok(Some(
                deliver_job(reminders, source, transport, job.clone()).await? == Some(true),
            ))
        },
        || tokio::time::Instant::now() < claim_deadline,
    )
    .await;
    if failures > 0 {
        tracing::warn!(failures, "journal push jobs failed");
    }
    source.current()?;
    scheduled.map(|_| ())
}

// Keep up to a pool's worth of provider requests in flight. Each request
// releases its connection before HTTP. A tick still processes at most 64 jobs.
async fn drain_tick<F>(attempt: impl Fn() -> F, can_claim: impl Fn() -> bool) -> usize
where
    F: Future<Output = Result<Option<bool>>>,
{
    join_all((0..PARALLEL_DELIVERIES).map(|_| drain_batch(&attempt, &can_claim)))
        .await
        .into_iter()
        .sum()
}

async fn drain_batch<F>(attempt: &impl Fn() -> F, can_claim: &impl Fn() -> bool) -> usize
where
    F: Future<Output = Result<Option<bool>>>,
{
    let mut failures = 0;
    for _ in 0..DELIVERY_BATCH / PARALLEL_DELIVERIES {
        if !can_claim() {
            break;
        }
        match attempt().await {
            Ok(None) => break,
            Ok(Some(_)) => {}
            Err(_) => failures += 1,
        }
    }
    failures
}

const MAX_ATTEMPTS: i32 = 5;

fn retry_delay_seconds(attempts: i32) -> Option<i32> {
    (1..MAX_ATTEMPTS)
        .contains(&attempts)
        .then(|| 30 << (attempts - 1))
}

async fn due_jobs(reminders: &Reminders, source: Source<'_>, limit: i64) -> Result<Vec<Job>> {
    Ok(sqlx::query_as(
        "SELECT q.intent_id,q.subscription_id,r.account_id,r.character_id,r.kind,r.entity_key,
                r.cut,r.due_at_ms,q.attempts,q.consent_revision
         FROM pd_journal_push_queue q JOIN pd_scoped_reminders r ON r.id=q.intent_id
         WHERE NOT q.claimed AND q.retry_at<=statement_timestamp()
           AND r.due_at_ms<=EXTRACT(EPOCH FROM statement_timestamp())*1000
           AND r.channel='web_push' AND r.state='delivered' AND (r.kind='bazaar')=$1
         ORDER BY r.due_at_ms,q.intent_id LIMIT $2",
    )
    .bind(matches!(source, Source::Bazaar(_)))
    .bind(limit)
    .fetch_all(&reminders.pool)
    .await?)
}

async fn deliver_one(
    reminders: &Reminders,
    source: Source<'_>,
    transport: &dyn Transport,
) -> Result<Option<bool>> {
    if !enabled(reminders.flags) || !source.current()? {
        return Ok(None);
    }
    let Some(job) = due_jobs(reminders, source, 1).await?.pop() else {
        return Ok(None);
    };
    deliver_job(reminders, source, transport, job).await
}

/// Commit the consent-checked claim before HTTP. Only a confirmed retryable
/// response reopens it. An ambiguous timeout or crash cannot trigger a resend.
async fn deliver_job(
    reminders: &Reminders,
    source: Source<'_>,
    transport: &dyn Transport,
    job: Job,
) -> Result<Option<bool>> {
    let mut tx = reminders.pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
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
    let bazaar = matches!(source, Source::Bazaar(_));
    let listing = if bazaar {
        oteryn_bazaar::moderation::lock_listing_policy(&mut tx).await?;
        if let Some((listing, deadline)) = super::jobs::bazaar_push_deadline(&intent)
            && super::jobs::lock_active_listing(&mut tx, listing, deadline).await?
        {
            Some((listing, deadline))
        } else {
            None
        }
    } else {
        None
    };
    // The account lock fences enrollment and preference changes and comes
    // before the queue row, as it does in account disposal.
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(intent.owner)
        .execute(&mut *tx)
        .await?;
    let attempt: Option<i32> = sqlx::query_scalar(
        "UPDATE pd_journal_push_queue q SET claimed=true,attempts=q.attempts+1
         FROM pd_scoped_reminders r
         WHERE q.intent_id=$1 AND q.attempts=$2 AND NOT q.claimed AND q.retry_at<=clock_timestamp()
           AND r.id=q.intent_id AND r.state='delivered'
           AND r.due_at_ms<=EXTRACT(EPOCH FROM clock_timestamp())*1000
         RETURNING q.attempts",
    )
    .bind(job.intent_id)
    .bind(job.attempts)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(attempt) = attempt else {
        return Ok(None);
    };
    let destination = sqlx::query_as::<_, (String, String, String, Option<i64>)>(
        "SELECT s.endpoint,s.p256dh,s.auth,s.expires_at_ms
         FROM pd_journal_push_subscriptions s JOIN accounts a ON a.id=s.account_id
         WHERE s.id=$1 AND s.account_id=$2 AND a.status='active' AND a.email_verified_at IS NOT NULL
           AND CASE WHEN $4 THEN EXISTS (
               SELECT 1 FROM pd_journal_reminder_preferences p
               WHERE p.account_id=a.id AND p.kind='bazaar' AND p.channel='web_push'
                 AND p.enabled AND p.consent_revision=$5
           ) ELSE NOT EXISTS (
               SELECT 1 FROM pd_journal_reminder_preferences p
               JOIN pd_scoped_reminders r ON r.id=$3
               WHERE p.account_id=a.id AND p.kind=r.kind AND p.channel='web_push'
                 AND (NOT p.enabled OR p.updated_at>r.created_at)
           ) END
           AND (s.expires_at_ms IS NULL OR s.expires_at_ms>EXTRACT(EPOCH FROM clock_timestamp())*1000)
         FOR SHARE OF s,a",
    )
    .bind(job.subscription_id)
    .bind(intent.owner)
    .bind(job.intent_id)
    .bind(bazaar)
    .bind(job.consent_revision)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((endpoint, p256dh, auth, expires_at_ms)) = destination else {
        tx.commit().await?;
        return Ok(Some(false));
    };
    let deadline = match source {
        Source::Journal(authority) => {
            let now: i64 = sqlx::query_scalar(
                "SELECT floor(EXTRACT(EPOCH FROM clock_timestamp())*1000)::bigint",
            )
            .fetch_one(&mut *tx)
            .await?;
            if now < intent.due_at_ms || !eligible(reminders.flags, &intent, authority, now)? {
                tx.commit().await?;
                return Ok(Some(false));
            }
            None
        }
        Source::Bazaar(_) => {
            if let Some((listing, deadline)) = listing
                && super::jobs::current_bazaar(
                    &mut tx,
                    listing,
                    intent.owner,
                    deadline,
                    Channel::WebPush,
                )
                .await?
            {
                Some(deadline)
            } else {
                tx.commit().await?;
                return Ok(Some(false));
            }
        }
    };
    if !source.current()? {
        tx.rollback().await?;
        return Ok(None);
    }
    tx.commit().await?;
    if !source.current()?
        || deadline.is_some_and(|ends_at| ends_at <= time::OffsetDateTime::now_utc())
        || expires_at_ms.is_some_and(|expires| now_ms().is_ok_and(|now| expires <= now))
    {
        return Ok(Some(false));
    }
    let subscription = Subscription {
        endpoint,
        keys: Keys { p256dh, auth },
        expires_at_ms,
        bazaar: false,
    };
    match transport.send(&subscription, job.intent_id).await? {
        SendOutcome::Sent => Ok(Some(true)),
        SendOutcome::Rejected => {
            tracing::warn!("journal push provider returned a terminal response");
            Ok(Some(false))
        }
        SendOutcome::Retryable {
            retry_after_seconds,
        } => {
            if let Some(seconds) = retry_delay_seconds(attempt)
                && let Ok(provider_delay) = i32::try_from(retry_after_seconds)
            {
                sqlx::query(
                    "WITH scheduled AS (SELECT clock_timestamp()+make_interval(secs=>$3) AS at)
                     UPDATE pd_journal_push_queue SET claimed=false,retry_at=scheduled.at
                     FROM scheduled
                     WHERE intent_id=$1 AND attempts=$2 AND claimed
                       AND ($4::timestamptz IS NULL OR scheduled.at<$4)",
                )
                .bind(job.intent_id)
                .bind(attempt)
                .bind(f64::from(seconds.max(provider_delay)))
                .bind(deadline)
                .execute(&reminders.pool)
                .await?;
            }
            Ok(Some(false))
        }
        SendOutcome::Expired => {
            sqlx::query("DELETE FROM pd_journal_push_subscriptions WHERE id=$1 AND account_id=$2")
                .bind(job.subscription_id)
                .bind(intent.owner)
                .execute(&reminders.pool)
                .await?;
            Ok(Some(false))
        }
    }
}

#[derive(Debug)]
pub enum SendOutcome {
    Sent,
    Expired,
    Retryable { retry_after_seconds: u64 },
    Rejected,
}

#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn send(&self, subscription: &Subscription, reference: Uuid) -> Result<SendOutcome>;
}

/// Browser Push API transport. Endpoints and authentication headers are kept out of logs.
pub struct WebPushTransport {
    key: VapidKey,
    contact: String,
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
}

impl std::fmt::Debug for WebPushTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebPushTransport").finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("journal push configuration unavailable")]
pub struct PushConfigurationError;

impl WebPushTransport {
    pub fn configured() -> std::result::Result<Option<Self>, PushConfigurationError> {
        if !enabled(configured_flags()) {
            return Ok(None);
        }
        let private_key = match std::env::var("OTERYN_JOURNAL_PUSH_VAPID_PRIVATE_KEY") {
            Ok(key) if !key.is_empty() => key,
            Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(_) => return Err(PushConfigurationError),
        };
        let contact = match std::env::var("OTERYN_PUBLIC_ORIGIN") {
            Ok(origin) if !origin.is_empty() => origin,
            Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(_) => return Err(PushConfigurationError),
        };
        let origin = url::Url::parse(&contact).map_err(|_| PushConfigurationError)?;
        if origin.scheme() != "https" || origin.origin().ascii_serialization() != contact {
            return Err(PushConfigurationError);
        }
        let key = VapidKey::from_base64(&private_key).ok_or(PushConfigurationError)?;
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::aws_lc_rs::default_provider())
            .map_err(|_| PushConfigurationError)?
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
        let response = tokio::time::timeout(Duration::from_secs(5), self.client.request(outbound))
            .await
            .map_err(|_| failure())?
            .map_err(|_| failure())?;
        Ok(provider_outcome(
            response.status(),
            response.headers(),
            SystemTime::now(),
        ))
    }
}

fn provider_outcome(status: StatusCode, headers: &HeaderMap, now: SystemTime) -> SendOutcome {
    match status {
        status if status.is_success() => SendOutcome::Sent,
        StatusCode::GONE | StatusCode::NOT_FOUND => SendOutcome::Expired,
        StatusCode::TOO_MANY_REQUESTS
        | StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::INTERNAL_SERVER_ERROR => SendOutcome::Retryable {
            retry_after_seconds: headers
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| {
                    if value.bytes().all(|byte| byte.is_ascii_digit()) && !value.is_empty() {
                        return Some(value.parse().unwrap_or(u64::MAX));
                    }
                    let delay = httpdate::parse_http_date(value)
                        .ok()?
                        .duration_since(now)
                        .ok()?;
                    Some(delay.as_secs() + u64::from(delay.subsec_nanos() != 0))
                })
                .unwrap_or_default(),
        },
        // An intermediary can report a gateway failure after upstream acceptance.
        _ => SendOutcome::Rejected,
    }
}

/// VAPID application server key (RFC 8292): a P-256 private scalar.
#[derive(Clone)]
struct VapidKey(p256::ecdsa::SigningKey);

impl VapidKey {
    /// Raw 32-byte private scalar, base64url without padding.
    fn from_base64(encoded: &str) -> Option<Self> {
        let raw = URL_SAFE_NO_PAD.decode(encoded).ok()?;
        if raw.len() != 32 {
            return None;
        }
        p256::ecdsa::SigningKey::from_slice(&raw).ok().map(Self)
    }

    /// Uncompressed SEC1 public key, as the browser `applicationServerKey`.
    fn public_key(&self) -> Vec<u8> {
        uncompressed(&p256::PublicKey::from(self.0.verifying_key()))
    }

    /// `Authorization` value: ES256 JWT for the endpoint origin, valid for 12 hours.
    fn authorization(&self, endpoint: &str, contact: &str, now_s: u64) -> Option<String> {
        use p256::ecdsa::{Signature, signature::Signer};
        let origin = url::Url::parse(endpoint).ok()?.origin();
        if !origin.is_tuple() {
            return None;
        }
        let claims = serde_json::json!({
            "aud": origin.ascii_serialization(),
            "exp": now_s.checked_add(12 * 60 * 60)?,
            "sub": contact,
        });
        let signed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).ok()?)
        );
        let signature: Signature = self.0.sign(signed.as_bytes());
        Some(format!(
            "vapid t={signed}.{}, k={}",
            URL_SAFE_NO_PAD.encode(signature.to_bytes()),
            URL_SAFE_NO_PAD.encode(self.public_key())
        ))
    }
}

fn uncompressed(key: &p256::PublicKey) -> Vec<u8> {
    use p256::elliptic_curve::sec1::ToSec1Point;
    key.to_sec1_point(false).as_bytes().to_vec()
}

/// RFC 8291 message encryption in one RFC 8188 `aes128gcm` record (rs 4096).
fn encrypt_aes128gcm(p256dh: &str, auth: &str, plaintext: &[u8]) -> Option<Vec<u8>> {
    use aes_gcm::{Aes128Gcm, KeyInit, Nonce, aead::Aead};
    use hkdf::Hkdf;
    use sha2_hkdf::Sha256;
    const RECORD_SIZE: u32 = 4096;
    // Single record: plaintext, the 0x02 delimiter and the 16-byte tag fit in `rs`.
    if plaintext.len() > 3800 {
        return None;
    }
    let receiver_raw = URL_SAFE_NO_PAD.decode(p256dh).ok()?;
    let receiver = p256::PublicKey::from_sec1_bytes(&receiver_raw).ok()?;
    let auth = URL_SAFE_NO_PAD.decode(auth).ok()?;
    let ephemeral = ephemeral_secret()?;
    let sender_raw = uncompressed(&ephemeral.public_key());
    let shared = p256::ecdh::diffie_hellman(ephemeral.to_nonzero_scalar(), receiver.as_affine());
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(&receiver_raw);
    key_info.extend_from_slice(&sender_raw);
    let mut ikm = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&auth), shared.raw_secret_bytes())
        .expand(&key_info, &mut ikm)
        .ok()?;
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).ok()?;
    let prk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut cek = [0u8; 16];
    prk.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .ok()?;
    let mut nonce = [0u8; 12];
    prk.expand(b"Content-Encoding: nonce\0", &mut nonce).ok()?;
    let mut record = plaintext.to_vec();
    record.push(0x02);
    let ciphertext = Aes128Gcm::new_from_slice(&cek)
        .ok()?
        .encrypt(&Nonce::from(nonce), record.as_slice())
        .ok()?;
    let mut body = salt.to_vec();
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(u8::try_from(sender_raw.len()).ok()?);
    body.extend_from_slice(&sender_raw);
    body.extend_from_slice(&ciphertext);
    Some(body)
}

fn ephemeral_secret() -> Option<p256::SecretKey> {
    // A random 32-byte string is a valid scalar except with probability ~2^-32.
    for _ in 0..4 {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).ok()?;
        if let Ok(secret) = p256::SecretKey::from_slice(&bytes) {
            return Some(secret);
        }
    }
    None
}

fn push_request(
    key: &VapidKey,
    contact: &str,
    subscription: &Subscription,
    reference: Uuid,
) -> Result<axum::http::Request<Full<Bytes>>> {
    let failure = || "journal push transport failed";
    if !endpoint_allowed(&subscription.endpoint) {
        return Err(failure().into());
    }
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| failure())?
        .as_secs();
    let authorization = key
        .authorization(&subscription.endpoint, contact, now_s)
        .ok_or_else(failure)?;
    let reference = reference.to_string();
    let body = encrypt_aes128gcm(
        &subscription.keys.p256dh,
        &subscription.keys.auth,
        reference.as_bytes(),
    )
    .ok_or_else(failure)?;
    // No redirect handling or request logging; the endpoint is the validated URI.
    let mut outbound = axum::http::Request::post(subscription.endpoint.as_str())
        .header("TTL", "0")
        .header(header::CONTENT_ENCODING, "aes128gcm")
        .header(header::CONTENT_LENGTH, body.len())
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::AUTHORIZATION, authorization)
        .body(Full::new(Bytes::from(body)))
        .map_err(|_| failure())?;
    if let Some(value) = outbound.headers_mut().get_mut(header::AUTHORIZATION) {
        value.set_sensitive(true);
    }
    Ok(outbound)
}

#[cfg(test)]
#[path = "push_tests.rs"]
mod tests;
