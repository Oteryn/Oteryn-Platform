//! Lease-backed outbox worker and interval cleanup schedules.

use oteryn_db::outbox::{self, Job, PgPool};
use oteryn_minigames::collection_pvp::expiry::TournamentExpiry;
use oteryn_notify::money_events;
use oteryn_playerdata::reminders::{Reminders, push};
use oteryn_playerdata::reports::{self, weekly};
use oteryn_support::sanctions::enforcement::{self, Command, Intent, Profile, Profiles};
use sqlx::Row;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc, time::Duration};

#[path = "observability_alerts.rs"]
mod observability_alerts;
mod token_retention;

pub type HandlerFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
pub type DeliveryFuture<'a> =
    Pin<Box<dyn Future<Output = Result<DeliveryOutcome, String>> + Send + 'a>>;

pub enum DeliveryOutcome {
    Complete,
    Deferred(Option<&'static str>),
    /// The job can never succeed; it is finished as dead without retries.
    Rejected(String),
}

/// Domain handlers validate payloads and deduplicate effects using the stable job ID.
/// Delivery is at least once: a process can stop after an effect but before acknowledgement.
pub trait Handler: std::fmt::Debug + Send + Sync {
    fn run<'a>(&'a self, job: &'a Job) -> HandlerFuture<'a>;

    fn deliver<'a>(&'a self, job: &'a Job) -> DeliveryFuture<'a> {
        Box::pin(async move { self.run(job).await.map(|()| DeliveryOutcome::Complete) })
    }
}

pub use oteryn_db::outbox::Cleanup;
#[derive(Debug)]
struct CleanupHandler(Arc<dyn Cleanup>);
impl Handler for CleanupHandler {
    fn run<'a>(&'a self, _job: &'a Job) -> HandlerFuture<'a> {
        self.0.clean()
    }
}
/// Prunes expired native ticket budget windows, one bounded batch per run.
#[derive(Debug)]
struct TicketBudgetCleanup(oteryn_gameauth::tickets::BudgetRetention);
impl Cleanup for TicketBudgetCleanup {
    fn clean(&self) -> HandlerFuture<'_> {
        Box::pin(async move { self.0.prune().await.map(|_| ()).map_err(|e| e.to_string()) })
    }
}
/// OTERYN_NATIVE_LOGIN_CHALLENGE_V1 counters and challenges past retention.
#[derive(Debug)]
struct NativeChallengeCleanup(oteryn_gameauth::oauth::challenge::Retention);
impl Cleanup for NativeChallengeCleanup {
    fn clean(&self) -> HandlerFuture<'_> {
        Box::pin(async move {
            self.0
                .prune()
                .await
                .map(|_| ())
                .map_err(|e| format!("native login challenge retention failed: {e:?}"))
        })
    }
}
const ENFORCEMENT_OVERDUE_JOB: &str = "support.enforcement-result-overdue";
const ENFORCEMENT_OVERDUE_ALARM: &str = "support.enforcement_result_overdue";

#[derive(Debug)]
struct EnforcementOverdue(oteryn_support::enforcement_overdue::Scan);
impl Cleanup for EnforcementOverdue {
    fn clean(&self) -> HandlerFuture<'_> {
        Box::pin(async move {
            loop {
                let operations = self
                    .0
                    .overdue()
                    .await
                    .map_err(|_| "enforcement overdue check failed".to_owned())?;
                if operations.is_empty() {
                    return Ok(());
                }
                for operation_ref in operations {
                    tracing::warn!(
                        name: ENFORCEMENT_OVERDUE_ALARM, %operation_ref,
                        operation_id = %operation_ref, "{ENFORCEMENT_OVERDUE_ALARM}"
                    );
                }
            }
        })
    }
}

/// Prunes expired credentials in batches and preserves the verification resend window.
#[derive(Debug)]
struct TokenCleanup(PgPool);
const TOKEN_CLEANUP_SQL: &str = "WITH obsolete AS (
    SELECT token_tid FROM (
        SELECT ctid AS token_tid, token_hash, updated_at, greatest((created_at AT TIME ZONE 'UTC') + interval '60 seconds',
                  CASE WHEN used_at IS NULL THEN expires_at AT TIME ZONE 'UTC' END) AS eligible_at
        FROM account_email_tokens WHERE purpose = 'verify_email'
    ) tokens
    WHERE eligible_at <= statement_timestamp() AT TIME ZONE 'UTC'
      AND updated_at <= statement_timestamp() - interval '60 seconds'
    ORDER BY eligible_at, token_hash LIMIT 1000 FOR UPDATE SKIP LOCKED
) DELETE FROM account_email_tokens WHERE ctid = ANY (ARRAY(SELECT token_tid FROM obsolete))";

impl Cleanup for TokenCleanup {
    fn clean(&self) -> HandlerFuture<'_> {
        Box::pin(async move {
            sqlx::query(TOKEN_CLEANUP_SQL)
                .execute(&self.0)
                .await
                .map_err(|error| error.to_string())?;
            token_retention::prune(&self.0)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

const ENFORCEMENT_EXPIRY_JOB: &str = "support.enforcement.expire";
const ENFORCEMENT_ALARM_JOB: &str = "support.enforcement.result-overdue";

#[derive(Debug)]
struct EnforcementExpiry {
    pool: PgPool,
    profiles: Profiles,
    character_expiry: Option<enforcement::Expiry>,
}

#[derive(serde::Deserialize)]
struct DecisionAudit {
    policy_revision: i64,
    decided_at_ms: i64,
    audit_ref: outbox::Uuid,
    correlation_id: outbox::Uuid,
}

impl EnforcementExpiry {
    async fn expire(&self) -> Result<(), enforcement::Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        if !enforcement::lock_expiry_publication(&mut tx).await? {
            return Ok(());
        }
        // The receipt and command writers share this fence. An older typed
        // stream may expire only from its current, confirmed receipt.
        sqlx::query("SELECT 1 FROM support_enforcement_counter WHERE singleton FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
        let due = sqlx::query(
            "SELECT c.sanction_stream_id, c.decision_revision, c.profile,
                    c.account_id, c.character_id, c.command
             FROM support_enforcement_commands c
             WHERE c.intent IN ('APPLY', 'REPLACE')
               AND CASE c.profile WHEN 'MUTE' THEN $1 WHEN 'JAIL' THEN $2 END
               AND NOT EXISTS (
                   SELECT 1 FROM support_character_enforcement_decisions typed
                   WHERE typed.sanction_id=c.sanction_stream_id
               )
               AND (NOT EXISTS (
                   SELECT 1 FROM support_enforcement_decisions typed
                   WHERE typed.id=c.sanction_stream_id
               ) OR EXISTS (
                   SELECT 1 FROM support_enforcement_current_results receipt
                   WHERE receipt.operation_id=c.operation_id AND receipt.terminal
                     AND receipt.state=CASE c.intent WHEN 'APPLY' THEN 'APPLIED' ELSE 'REPLACED' END
                     AND (convert_from(receipt.result,'UTF8')::jsonb->>'accepted_decision_revision')::bigint=c.decision_revision
               ))
               AND (convert_from(c.command,'UTF8')::jsonb->>'expires_at_ms')::bigint
                   <= floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint
               AND NOT EXISTS (
                   SELECT 1 FROM support_enforcement_commands newer
                   WHERE newer.sanction_stream_id = c.sanction_stream_id
                     AND (newer.decision_revision, newer.position) > (c.decision_revision, c.position)
               )
             ORDER BY c.position LIMIT 32",
        )
        .bind(self.profiles.enabled(Profile::Mute))
        .bind(self.profiles.enabled(Profile::Jail))
        .fetch_all(&mut *tx)
        .await?;
        for row in due {
            let profile = match row.try_get::<&str, _>("profile")? {
                "MUTE" => Profile::Mute,
                "JAIL" => Profile::Jail,
                _ => return Err(enforcement::Error::Encoding),
            };
            let audit: DecisionAudit = serde_json::from_slice(row.try_get("command")?)
                .map_err(|_| enforcement::Error::Encoding)?;
            let command = Command {
                operation_id: oteryn_core::new_id(),
                sanction_stream_id: row.try_get("sanction_stream_id")?,
                intent: Intent::Expire,
                profile,
                decision_revision: row.try_get("decision_revision")?,
                prior_decision_revision: None,
                policy_revision: audit.policy_revision,
                account_id: row.try_get("account_id")?,
                character_id: row.try_get("character_id")?,
                effective_at_ms: None,
                expires_at_ms: None,
                reason_code: None,
                decided_at_ms: audit.decided_at_ms,
                audit_ref: audit.audit_ref,
                correlation_id: audit.correlation_id,
            };
            // The journal rechecks the revision under its publication lock.
            match enforcement::record(&mut tx, &self.profiles, &command).await {
                Ok(_) | Err(enforcement::Error::Stale) => {}
                Err(error) => return Err(error),
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

impl Cleanup for EnforcementExpiry {
    fn clean(&self) -> HandlerFuture<'_> {
        Box::pin(async move {
            self.expire().await.map_err(|error| error.to_string())?;
            if let Some(character_expiry) = &self.character_expiry {
                character_expiry.clean().await?;
            }
            Ok(())
        })
    }
}

#[derive(Debug)]
pub struct Registry {
    disabled: Vec<String>,
    email_change_origin: Option<String>,
    coin_refunds: Option<Arc<oteryn_payments::refund_policy::Dispatch>>,
    handlers: BTreeMap<String, Arc<dyn Handler>>,
    schedules: BTreeMap<String, i32>,
    staff_invite_recovery: Option<Arc<dyn Cleanup>>,
    execution_budget: Duration,
    heartbeat_interval: Duration,
    shutdown_budget: Duration,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            // Keep this producer's mail on rollback builds without an invite
            // consumer. Registering the consumer re-enables claims for the kind.
            disabled: vec![
                oteryn_admin::staff_invites::MAIL_KIND.into(),
                oteryn_admin::rbac::staff::MAIL_JOB.into(),
                "cleanup.staff-invite-rollback".into(),
            ],
            email_change_origin: None,
            coin_refunds: None,
            handlers: BTreeMap::new(),
            schedules: BTreeMap::new(),
            staff_invite_recovery: None,
            execution_budget: Duration::from_secs(30),
            heartbeat_interval: Duration::from_secs(15),
            shutdown_budget: Duration::from_secs(10),
        }
    }
}
impl Registry {
    #[cfg(test)]
    pub(crate) fn handles(&self, kind: &str) -> bool {
        self.handlers.contains_key(kind)
    }

    /// Duplicate registrations are refused instead of silently changing ownership.
    pub fn register(&mut self, kind: &str, handler: Arc<dyn Handler>) -> Result<(), String> {
        if kind.trim().is_empty() || kind.len() > 128 || self.handlers.contains_key(kind) {
            return Err("invalid or duplicate job kind".into());
        }
        self.disabled.retain(|disabled| disabled != kind);
        self.handlers.insert(kind.into(), handler);
        Ok(())
    }
    pub fn cleanup(
        &mut self,
        kind: &str,
        seconds: i32,
        cleanup: Arc<dyn Cleanup>,
    ) -> Result<(), String> {
        if seconds <= 0 {
            return Err("cleanup interval must be positive".into());
        }
        self.register(kind, Arc::new(CleanupHandler(cleanup)))?;
        self.schedules.insert(kind.into(), seconds);
        Ok(())
    }
    pub(crate) fn enable_staff_invite_recovery(
        &mut self,
        cleanup: Arc<dyn Cleanup>,
    ) -> Result<(), String> {
        // Drain slots left by earlier releases that know this kind.
        self.register(
            "cleanup.staff-invite-rollback",
            Arc::new(CleanupHandler(cleanup.clone())),
        )?;
        self.staff_invite_recovery = Some(cleanup);
        Ok(())
    }
    async fn schedule(&self, pool: &PgPool) -> Result<(), outbox::Error> {
        let mut lanes = tokio::task::JoinSet::new();
        let width = pool
            .options()
            .get_max_connections()
            .saturating_sub(1)
            .clamp(1, 4) as usize;
        let mut remaining = self.schedules.iter();
        let budget = self.execution_budget.min(Duration::from_secs(1));
        let mut failure = None;
        loop {
            while lanes.len() < width {
                let Some((kind, &seconds)) = remaining.next() else {
                    break;
                };
                let kind = kind.clone();
                let pool = pool.clone();
                lanes.spawn(async move {
                    let result = schedule_scan(&pool, &kind, seconds, budget).await;
                    (kind, result)
                });
            }
            let Some(lane) = lanes.join_next().await else {
                break;
            };
            let (kind, result) =
                lane.map_err(|_| outbox::Error::Protocol("scheduler task stopped".into()))?;
            if let Err(error) = result {
                tracing::warn!(%kind, "periodic schedule failed");
                failure = Some(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
    #[cfg(test)]
    pub(crate) async fn batch(&self, pool: &PgPool) -> Result<usize, Box<dyn std::error::Error>> {
        self.claim_and_deliver(pool, || {}).await
    }

    /// Batch jobs start together and renew leases while handlers are in flight.
    async fn claim_and_deliver(
        &self,
        pool: &PgPool,
        begin_claim: impl FnOnce(),
    ) -> Result<usize, Box<dyn std::error::Error>> {
        // Preserve connection hooks (including tenant/search_path settings), but
        // reserve independent capacity before handlers can occupy the shared pool.
        let leases = pool
            .options()
            .clone()
            .max_connections(2)
            .min_connections(0)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with((*pool.connect_options()).clone())
            .await?;
        begin_claim();
        let jobs = outbox::claim_filtered_with_deadline(
            pool,
            16,
            60,
            self.execution_budget,
            &self.disabled,
            |query| {
                if let Some(refunds) = &self.coin_refunds {
                    refunds.restrict_claim(query);
                }
            },
        )
        .await?;
        let count = jobs.len();
        let mut tasks = tokio::task::JoinSet::new();
        for job in jobs {
            let pool = pool.clone();
            let leases = leases.clone();
            let handler = self.handlers.get(&job.kind).cloned();
            let budget = self.execution_budget;
            let heartbeat_interval = self.heartbeat_interval;
            tasks.spawn(async move {
                let id = job.id;
                // Covers the handler, lease renewals and acknowledgement. Dropping
                // transactional work queues rollback; no acknowledgement is made
                // on timeout, so lease expiry and domain idempotency own retry.
                match tokio::time::timeout(budget, execute(&pool, &leases, job, handler, heartbeat_interval)).await {
                    Ok(result) => result,
                    Err(_) => {
                        tracing::warn!(%id, "outbox execution deadline exceeded; lease left for retry");
                        Ok(())
                    }
                }
            });
        }
        // Drain in-flight work even if another job loses its lease or a database call fails.
        let mut failure = None;
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failure = Some(error.to_string()),
                Err(error) => failure = Some(error.to_string()),
            }
        }
        if let Some(error) = failure {
            return Err(error.into());
        }
        Ok(count)
    }
}
async fn execute(
    pool: &PgPool,
    leases: &PgPool,
    job: Job,
    handler: Option<Arc<dyn Handler>>,
    heartbeat_interval: Duration,
) -> Result<(), outbox::Error> {
    execute_observed(pool, leases, job, handler, heartbeat_interval, || {}).await
}

// The observer marks polling a renewal, before connection acquisition. Tests
// can synchronize pool exhaustion without relying on a timer or a global hook.
async fn execute_observed(
    pool: &PgPool,
    leases: &PgPool,
    job: Job,
    handler: Option<Arc<dyn Handler>>,
    heartbeat_interval: Duration,
    renewal_started: impl Fn(),
) -> Result<(), outbox::Error> {
    if job.kind == "email.account_exists" {
        // Retention skips live leases. Delete residual mail for disposed accounts
        // while this claim still owns the row, before handing it to the mailer.
        let removed = sqlx::query(
            "DELETE FROM outbox j
             WHERE j.id=$1 AND j.attempts=$2 AND j.state='running'
               AND j.leased_until>clock_timestamp()
               AND EXISTS (
                 SELECT 1 FROM account_terminations t
                 WHERE t.account_id::text=j.payload->>'account_id' AND t.disposed_at IS NOT NULL
               )",
        )
        .bind(job.id)
        .bind(job.attempts)
        .execute(pool)
        .await?
        .rows_affected();
        if removed == 1 {
            return Ok(());
        }
    }
    let Some(handler) = handler else {
        let error = match job.kind.as_str() {
            "cleanup.support" => format!("retired job kind: {}", job.kind),
            _ => format!("unknown job kind: {}", job.kind),
        };
        outbox::finish(pool, &job, Some(&error), true).await?;
        return Ok(());
    };
    let future = handler.deliver(&job);
    tokio::pin!(future);
    // The claim has just set the lease, so the first renewal waits one interval.
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + heartbeat_interval,
        heartbeat_interval,
    );
    let result = loop {
        tokio::select! {
            result = &mut future => break result,
            _ = heartbeat.tick() => {
                let renewal = async {
                    renewal_started();
                    tokio::time::timeout(Duration::from_secs(5), outbox::renew(leases, &job, 60)).await
                };
                tokio::pin!(renewal);
                tokio::select! {
                    result = &mut future => break result,
                    renewed = &mut renewal => {
                        let Ok(renewed) = renewed else {
                            tracing::warn!(id = %job.id, "outbox renewal deadline exceeded; lease left for retry");
                            return Ok(());
                        };
                        let owned = renewed?;
                        if !owned {
                            return Err(outbox::Error::Protocol("outbox lease lost".into()));
                        }
                    }
                }
            }
        }
    };
    let acknowledged = match result {
        Ok(DeliveryOutcome::Complete) => outbox::finish(pool, &job, None, false).await?,
        Err(error) => outbox::finish(pool, &job, Some(&error), false).await?,
        Ok(DeliveryOutcome::Rejected(error)) => {
            outbox::finish(pool, &job, Some(&error), true).await?
        }
        Ok(DeliveryOutcome::Deferred(reason))
            if matches!(
                job.kind.as_str(),
                oteryn_admin::staff_invites::MAIL_KIND | oteryn_admin::rbac::staff::MAIL_JOB
            ) =>
        {
            outbox::defer_invitation_with_reason(pool, &job, reason).await?
        }
        Ok(DeliveryOutcome::Deferred(reason)) => {
            // The handler has finished and no further acknowledgement can use
            // this claim. Release the live lease and return its attempt together.
            sqlx::query(
                "UPDATE outbox SET state='pending', attempts=attempts-1,
                    run_after=clock_timestamp()+interval '1 minute', leased_until=NULL,
                    last_error=$3, updated_at=clock_timestamp()
                 WHERE id=$1 AND attempts=$2 AND state='running' AND leased_until>clock_timestamp()",
            )
            .bind(job.id)
            .bind(job.attempts)
            .bind(reason)
            .execute(pool)
            .await?
            .rows_affected()
                == 1
        }
    };
    if !acknowledged {
        return Err(outbox::Error::Protocol(
            "outbox lease lost before acknowledgement".into(),
        ));
    }
    Ok(())
}
// Only cleanup registrations reach this path. They scan current durable state and
// receive no slot data. Ordinary delivery jobs and attempted retries retain their
// original order, identity and backoff. Keep one fresh scan while workers catch up.
async fn schedule_scan(
    pool: &PgPool,
    kind: &str,
    seconds: i32,
    budget: Duration,
) -> Result<(), outbox::Error> {
    tokio::time::timeout(budget, async {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .bind(format!("{}ms",budget.as_millis().max(1)))
            .execute(&mut *tx).await?;
        let pending: bool = sqlx::query_scalar(
            "WITH slots AS MATERIALIZED (
                SELECT id, schedule_slot FROM outbox
                WHERE kind=$1 AND state IN ('pending','running') AND schedule_slot IS NOT NULL
                  AND payload='{}'::jsonb AND idempotency_key='schedule:' || schedule_slot::text
                ORDER BY schedule_slot DESC LIMIT 1001
             ), obsolete AS (
                SELECT o.id FROM outbox o
                WHERE o.id IN (SELECT id FROM slots ORDER BY schedule_slot DESC OFFSET 1)
                  AND o.state='pending' AND o.attempts=0 AND o.last_error IS NULL FOR UPDATE SKIP LOCKED
             ), pruned AS (
                DELETE FROM outbox WHERE id IN (SELECT id FROM obsolete)
             ) SELECT EXISTS(SELECT FROM slots)"
        ).bind(kind).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        if !pending {
            outbox::schedule_with_deadline(pool, kind, seconds, budget).await?;
        }
        Ok(())
    }).await.map_err(|_| outbox::Error::Protocol("outbox scheduling deadline exceeded".into()))?
}

async fn run_until(
    pool: PgPool,
    registry: Registry,
    shutdown: impl Future<Output = ()>,
    progress_interval: Duration,
    on_drain: impl FnOnce(),
) -> Result<(), Box<dyn std::error::Error>> {
    use oteryn_identity::email_change::readiness;
    let _email_presence = registry.email_change_origin.as_ref().map(|origin| {
        readiness::Presence::start(pool.clone(), readiness::Role::Worker, origin.clone())
    });
    let recovery = async {
        if let Some(cleanup) = &registry.staff_invite_recovery {
            // An older worker can discard an outbox job it doesn't recognize.
            // Scan at startup and periodically without publishing a recovery slot.
            loop {
                let delay =
                    match tokio::time::timeout(registry.execution_budget, cleanup.clean()).await {
                        Ok(Ok(())) => Duration::from_secs(60),
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "staff invite recovery failed");
                            Duration::from_secs(2)
                        }
                        Err(_) => {
                            tracing::warn!("staff invite recovery deadline exceeded");
                            Duration::from_secs(2)
                        }
                    };
                tokio::time::sleep(delay).await;
            }
        }
        std::future::pending::<std::convert::Infallible>().await
    };
    let scheduled = AtomicBool::new(registry.schedules.is_empty());
    let scheduler = async {
        loop {
            let cycle =
                tokio::time::timeout(registry.execution_budget, registry.schedule(&pool)).await;
            scheduled.store(matches!(cycle, Ok(Ok(()))), Ordering::Relaxed);
            match cycle {
                Ok(Ok(())) => tracing::debug!(
                    kinds = registry.schedules.len(),
                    "periodic scheduling completed"
                ),
                Ok(Err(_)) => tracing::warn!("periodic scheduling partially failed"),
                Err(_) => tracing::warn!("periodic scheduling deadline exceeded"),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    tokio::select! {
        biased;
        () = scheduler => Err("scheduler stopped".into()),
        result = run_outbox_until(&pool, &registry, &scheduled, shutdown, progress_interval, on_drain) => result,
        never = recovery => match never {},
    }
}

async fn run_outbox_until(
    pool: &PgPool,
    registry: &Registry,
    scheduled: &AtomicBool,
    shutdown: impl Future<Output = ()>,
    progress_interval: Duration,
    on_drain: impl FnOnce(),
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::pin!(shutdown);
    let mut progress_due = tokio::time::Instant::now();
    let weekly_enabled = registry.schedules.contains_key(weekly::SCHEDULE_JOB)
        && registry.handlers.contains_key(weekly::DELIVERY_JOB);
    // Opt-ins are offered only while this connection holds the presence lock.
    let mut weekly_presence: Option<sqlx::PgConnection> = None;
    let mut weekly_due = progress_due;
    loop {
        let claim_started = AtomicBool::new(false);
        let batch =
            registry.claim_and_deliver(pool, || claim_started.store(true, Ordering::Relaxed));
        tokio::pin!(batch);
        let count = tokio::select! {
            biased;
            () = &mut shutdown => {
                // Pool setup has no claim to drain. Polling it again here could
                // start a claim after shutdown. Let an issued claim drive to
                // completion so a committed lease can be delivered.
                if !claim_started.load(Ordering::Relaxed) {
                    return Ok(());
                }
                on_drain();
                tracing::info!(name: "outbox_worker_drain_started", "outbox worker draining in-flight batch");
                if let Ok(result) = tokio::time::timeout(registry.shutdown_budget, &mut batch).await {
                    result?;
                } else {
                    // Dropping batch drops its JoinSet, aborting every remaining
                    // delivery. Their unacknowledged leases remain retryable.
                    tracing::warn!("outbox shutdown drain deadline exceeded; cancelling batch");
                }
                return Ok(());
            }
            result = &mut batch => match result {
                Ok(count) => count,
                Err(_) => {
                    tracing::warn!("outbox batch failed; retrying");
                    tokio::select! {
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                    }
                }
            },
        };
        // The shared release heartbeat attests to both consumers and scheduling.
        if tokio::time::Instant::now() >= progress_due && scheduled.load(Ordering::Relaxed) {
            if let Err(error) = oteryn_admin::system::record_worker_heartbeat(pool).await {
                tracing::warn!(%error, "worker progress could not be recorded");
            }
            progress_due = tokio::time::Instant::now() + progress_interval;
        }
        if weekly_enabled && tokio::time::Instant::now() >= weekly_due {
            let refresh = async {
                if let Some(mut connection) = weekly_presence.take()
                    && sqlx::Connection::ping(&mut connection).await.is_ok()
                {
                    return Ok(connection);
                }
                weekly::register_worker(pool).await
            };
            match tokio::time::timeout(Duration::from_secs(5), refresh).await {
                Ok(Ok(connection)) => weekly_presence = Some(connection),
                _ => tracing::warn!("weekly email worker presence could not be recorded"),
            }
            weekly_due = tokio::time::Instant::now() + progress_interval;
        }
        if count == 0 {
            tokio::select! {
                () = &mut shutdown => return Ok(()),
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }
}
const REMINDER_PUSH_JOB: &str = "playerdata.reminders.push";

#[derive(Debug)]
struct ReminderPush {
    authority: Arc<oteryn_bazaar::game::runtime::Config>,
    reminders: Reminders,
    transport: push::WebPushTransport,
}

impl Cleanup for ReminderPush {
    fn clean(&self) -> HandlerFuture<'_> {
        Box::pin(async move {
            push::dispatch_due(&self.reminders, &self.transport, &|| {
                self.authority.current()?;
                Ok(true)
            })
            .await
            .map_err(|_| "journal push dispatch failed".to_owned())
        })
    }
}

fn register_journal_cleanup(registry: &mut Registry, pool: &PgPool) -> Result<(), String> {
    registry.cleanup(
        "cleanup.journal-payloads",
        10,
        Arc::new(oteryn_playerdata::retention::Retention(pool.clone())),
    )
}

fn register_weekly_reports(
    registry: &mut Registry,
    reports: reports::Reports,
    sender: Arc<dyn oteryn_notify::EmailSender>,
    unsubscribe: oteryn_notify::Unsubscribe,
    origin: String,
) -> Result<(), String> {
    if !reports.flags.enabled || !reports.flags.weekly_email {
        registry
            .disabled
            .extend([weekly::SCHEDULE_JOB.into(), weekly::DELIVERY_JOB.into()]);
        return Ok(());
    }
    // Weekly mail shares the localized unsubscribe routes with operational mail.
    // Without them only the weekly jobs stop; the rest of the worker keeps running.
    if !unsubscribe.operational_ready() {
        tracing::warn!(
            "weekly report email disabled: OTERYN_NOTIFY_UNSUBSCRIBE_URL must be an HTTPS unsubscribe URL"
        );
        registry
            .disabled
            .extend([weekly::SCHEDULE_JOB.into(), weekly::DELIVERY_JOB.into()]);
        return Ok(());
    }
    let worker = Arc::new(
        weekly::WeeklyEmail::new(reports, sender, unsubscribe, origin)
            .map_err(|_| "weekly report email origin must be an HTTPS origin")?,
    );
    registry.cleanup(weekly::SCHEDULE_JOB, 60, worker.clone())?;
    registry.register(weekly::DELIVERY_JOB, worker)
}

fn register_playerdata_jobs(
    registry: &mut Registry,
    pool: &PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    register_journal_cleanup(registry, pool)?;
    let flags = reports::Flags::from_lookup(|key| std::env::var(key).ok());
    if !flags.enabled || !flags.weekly_email {
        registry
            .disabled
            .extend([weekly::SCHEDULE_JOB.into(), weekly::DELIVERY_JOB.into()]);
        return Ok(());
    }
    let reports =
        reports::Reports::with_session_source(pool.clone(), flags, |key| std::env::var(key).ok());
    let sender = oteryn_notify::SmtpSender::configured_with_portal_sender()
        .map_err(|_| "weekly report email SMTP configuration invalid")?;
    let unsubscribe = oteryn_notify::Unsubscribe::configured()
        .map_err(|_| "weekly report email unsubscribe configuration invalid")?;
    let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")?;
    register_weekly_reports(registry, reports, Arc::new(sender), unsubscribe, origin)?;
    Ok(())
}

impl Handler for weekly::WeeklyEmail {
    fn run<'a>(&'a self, job: &'a Job) -> HandlerFuture<'a> {
        Box::pin(async move {
            match Handler::deliver(self, job).await? {
                DeliveryOutcome::Complete => Ok(()),
                DeliveryOutcome::Deferred(_) => Err("weekly report source unavailable".into()),
                DeliveryOutcome::Rejected(error) => Err(error),
            }
        })
    }

    fn deliver<'a>(&'a self, job: &'a Job) -> DeliveryFuture<'a> {
        Box::pin(async move {
            match weekly::WeeklyEmail::deliver_queued(self, job).await {
                Ok(weekly::Delivery::Complete) => Ok(DeliveryOutcome::Complete),
                Ok(weekly::Delivery::SourceUnavailable) => Ok(DeliveryOutcome::Deferred(None)),
                Err(error) => Err(error.to_string()),
            }
        })
    }
}

fn register_security_notifications(
    registry: &mut Registry,
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(delivery) = crate::sessions_http::delivery(pool)? {
        registry.notifications(delivery)?;
    }
    Ok(())
}
const STATS_WATCHES_JOB: &str = "stats.watches";
const COMMERCE_REFUND_JOB: &str = "commerce.refund";

pub(crate) async fn configured(pool: PgPool) -> Result<Registry, Box<dyn std::error::Error>> {
    let mut registry = Registry::default();
    let lookup = |key: &str| std::env::var(key).ok();
    if let Some(expiry) =
        oteryn_payments::order_expiry::OrderExpiry::configured(pool.clone(), lookup)
    {
        registry.cleanup(
            oteryn_payments::order_expiry::JOB_KIND,
            60,
            Arc::new(expiry),
        )?;
    }
    if let Some(refunds) =
        oteryn_payments::refund_policy::Dispatch::configured_delivery(pool.clone(), lookup)
    {
        let refunds = Arc::new(refunds);
        registry.register(oteryn_payments::refund_policy::JOB_KIND, refunds.clone())?;
        registry.coin_refunds = Some(refunds);
    }
    if let Some(recovery) =
        oteryn_payments::refund_policy::Dispatch::configured_recovery(pool.clone(), lookup)
    {
        registry.cleanup(
            oteryn_payments::refund_policy::RECOVERY_JOB,
            60,
            Arc::new(recovery),
        )?;
    }
    if let Some(scan) = oteryn_payments::stripe::Reconciliation::configured(pool.clone(), lookup) {
        registry.cleanup(
            oteryn_payments::stripe::Reconciliation::JOB,
            60,
            Arc::new(scan),
        )?;
    }
    if let Some(recovery) = oteryn_payments::stripe::Recovery::configured(pool.clone()) {
        registry.cleanup(
            oteryn_payments::stripe::Recovery::JOB,
            5,
            Arc::new(recovery),
        )?;
    }
    if std::env::var("OTERYN_ADMIN_COMMERCE").as_deref() == Ok("true")
        && std::env::var("OTERYN_REFUNDS_ENABLED").as_deref() == Ok("true")
        && let Some(adapter) = oteryn_admin::commerce::configured_payment_adapter(pool.clone())?
    {
        registry.commerce_refunds(oteryn_admin::commerce::RefundDelivery {
            pool: pool.clone(),
            adapter,
        })?;
    }
    if std::env::var("OTERYN_PAYMENTS_ENABLED").as_deref() == Ok("true")
        && std::env::var("OTERYN_WALLET_ENABLED").as_deref() == Ok("true")
    {
        let capacity_refunds_enabled = registry.handlers.contains_key(COMMERCE_REFUND_JOB);
        crate::wallet_topup::register(&mut registry, pool.clone(), capacity_refunds_enabled)?;
    }
    if let Some(runtime) = oteryn_bazaar::game::runtime::Runtime::configured(pool.clone()).await? {
        registry.cleanup(
            oteryn_bazaar::PORTAL_NOTICE_JOB,
            1,
            Arc::new(oteryn_bazaar::PortalNotices(runtime.clone())),
        )?;
        let authority = runtime.config.clone();
        registry.cleanup("bazaar.authority", 1, Arc::new(runtime))?;
        if let Some(transport) = push::WebPushTransport::configured()? {
            registry.cleanup(
                REMINDER_PUSH_JOB,
                1,
                Arc::new(ReminderPush {
                    authority,
                    reminders: Reminders {
                        pool: pool.clone(),
                        flags: push::configured_flags(),
                    },
                    transport,
                }),
            )?;
        }
    }
    registry.cleanup(
        "league.retention",
        1,
        Arc::new(oteryn_minigames::league::runtime::Retention { pool: pool.clone() }),
    )?;
    if oteryn_minigames::league::config::enabled() {
        registry.cleanup(
            "league.ingest",
            1,
            Arc::new(oteryn_minigames::league::runtime::FeedJob { pool: pool.clone() }),
        )?;
    }
    if let Some(expiry) = TournamentExpiry::configured(pool.clone()) {
        registry.cleanup(TournamentExpiry::JOB, 60, Arc::new(expiry))?;
    }
    registry.cleanup(
        "cleanup.world-kills",
        3600,
        Arc::new(oteryn_stats::world::kills::Retention(pool.clone())),
    )?;
    registry.cleanup(
        "community.today.retention",
        3600,
        Arc::new(oteryn_community::today::Retention(pool.clone())),
    )?;
    registry.cleanup(
        "cleanup.game-logins",
        60,
        Arc::new(oteryn_playerdata::logins::Retention(pool.clone())),
    )?;
    register_playerdata_jobs(&mut registry, &pool)?;
    oteryn_stats::watch::register(&pool, |job| registry.cleanup(STATS_WATCHES_JOB, 1, job))?;
    crate::reset_delivery::register(&mut registry, pool.clone())?;
    crate::registration_delivery::register(&mut registry, pool.clone())?;
    if std::env::var("PORTAL_REFERRALS_ENABLED").as_deref() == Ok("true") {
        registry.cleanup(
            "referrals.process",
            60,
            Arc::new(oteryn_community::referrals::campaign::Worker::configured(
                pool.clone(),
            )?),
        )?;
    }
    let closure = crate::account_closure::configured(pool.clone())?;
    tracing::debug!(
        game_enabled = closure.game_enabled(),
        "configured account closure worker"
    );
    registry.cleanup(
        "identity.account-closure-audit",
        3600,
        Arc::new(oteryn_identity::termination::game_closure::AuditRetention(
            pool.clone(),
        )),
    )?;
    registry.cleanup(
        "identity.finalize-terminations",
        closure.worker_interval_seconds(),
        Arc::new(closure.terminations),
    )?;
    registry.cleanup(
        "identity.platform-retention",
        3600,
        Arc::new(oteryn_identity::termination::retention::Retention(
            pool.clone(),
        )),
    )?;
    if let Some(archive) =
        oteryn_identity::termination::retention_archive::RetentionArchive::configured(
            pool.clone(),
            lookup,
        )
    {
        registry.cleanup(
            oteryn_identity::termination::retention_archive::JOB_KIND,
            3600,
            Arc::new(archive),
        )?;
    }
    register_security_notifications(&mut registry, pool.clone())?;
    if std::env::var(money_events::ENABLED_ENV).as_deref() == Ok("true") {
        registry.cleanup(
            money_events::SCAN_JOB,
            60,
            Arc::new(money_events::Worker::configured(pool.clone())),
        )?;
    }
    observability_alerts::register(&mut registry, pool.clone())?;
    registry.cleanup(
        "cleanup.deaths",
        3600,
        Arc::new(oteryn_community::deaths::Cleanup { pool: pool.clone() }),
    )?;
    if std::env::var("PORTAL_STATS_ENABLED").as_deref() == Ok("true") {
        registry.cleanup(
            "stats.poll",
            60,
            Arc::new(oteryn_stats::worker::StatisticsJob {
                pool: pool.clone(),
                enabled: true,
            }),
        )?;
    }
    registry.cleanup(
        "cleanup.sessions",
        3600,
        Arc::new(oteryn_web::session::SessionCleanup { pool: pool.clone() }),
    )?;
    registry.cleanup(
        "cleanup.rate-limits",
        60,
        Arc::new(oteryn_web::ratelimit::RateLimitCleanup { pool: pool.clone() }),
    )?;
    if std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("true") {
        registry.cleanup(
            "operations.refresh-statistics",
            300,
            Arc::new(oteryn_admin::operations::StatisticsRefresh { pool: pool.clone() }),
        )?;
    }
    if oteryn_admin::console::IntegrityEvaluation::enabled() {
        registry.cleanup(
            "integrity.evaluate",
            300,
            Arc::new(oteryn_admin::console::IntegrityEvaluation { pool: pool.clone() }),
        )?;
    }
    if oteryn_admin::console::AnalyticsHistory::enabled() {
        registry.cleanup(
            "analytics.history",
            60,
            Arc::new(oteryn_admin::console::AnalyticsHistory::configured(
                pool.clone(),
            )),
        )?;
    }
    registry.cleanup(
        "cleanup.game-ticket-budgets",
        60,
        Arc::new(TicketBudgetCleanup(
            oteryn_gameauth::tickets::BudgetRetention { pool: pool.clone() },
        )),
    )?;
    registry.cleanup(
        "cleanup.native-login-challenge",
        60,
        Arc::new(NativeChallengeCleanup(
            oteryn_gameauth::oauth::challenge::Retention { pool: pool.clone() },
        )),
    )?;
    registry.cleanup(
        "cleanup.passkeys",
        300,
        Arc::new(oteryn_identity::passkeys::PasskeyCleanup { pool: pool.clone() }),
    )?;
    registry.cleanup(
        "cleanup.mfa",
        3600,
        Arc::new(oteryn_identity::mfa::MfaCleanup { pool: pool.clone() }),
    )?;
    registry.cleanup(
        "cleanup.hunting-places",
        3600,
        Arc::new(oteryn_playerdata::places::PlacesRetention { pool: pool.clone() }),
    )?;
    registry.cleanup("cleanup.tokens", 3600, Arc::new(TokenCleanup(pool.clone())))?;
    registry.cleanup(
        "cleanup.support-tickets",
        3600,
        Arc::new(oteryn_support::tickets::Retention { pool: pool.clone() }),
    )?;
    let enforcement = oteryn_support::sanctions::enforcement::Settings::from_lookup(|key| {
        std::env::var(key).ok()
    });
    if enforcement.reader_enabled {
        let profiles = crate::game_routes::Configuration::from_env()?.enforcement_expiry_profiles();
        let character_expiry = (profiles.enabled(Profile::Mute) || profiles.enabled(Profile::Jail))
            .then(|| enforcement::Expiry::new(pool.clone(), profiles));
        let overdue = Arc::new(EnforcementOverdue(
            oteryn_support::enforcement_overdue::Scan::new(pool.clone()),
        ));
        registry.cleanup(ENFORCEMENT_OVERDUE_JOB, 10, overdue.clone())?;
        // Drain already queued work through the same durable scan.
        registry.register(ENFORCEMENT_ALARM_JOB, Arc::new(CleanupHandler(overdue)))?;
        registry.cleanup(
            ENFORCEMENT_EXPIRY_JOB,
            10,
            Arc::new(EnforcementExpiry {
                pool: pool.clone(),
                profiles,
                character_expiry,
            }),
        )?;
    }
    let ip_bans = oteryn_admin::ip_bans::Settings::from_lookup(&|key| std::env::var(key).ok())?;
    if ip_bans.is_some() {
        registry.cleanup(
            "support.ip-bans.expire",
            10,
            Arc::new(oteryn_admin::ip_bans::ExpiryJob { pool: pool.clone() }),
        )?;
    }
    if let Some(worker) = oteryn_identity::email_change::Worker::configured(pool.clone())? {
        if worker.service.ready() {
            registry.email_change_origin = Some(worker.service.origin.clone());
        }
        registry.cleanup("identity.email-change", 60, Arc::new(worker))?;
    }
    let admin_control = oteryn_admin::control::Config::from_env();
    if admin_control.enabled {
        registry.cleanup(
            "admin.control.expire",
            10,
            Arc::new(oteryn_admin::control::ExpiryJob(
                oteryn_admin::control::Store::new(pool.clone(), admin_control),
            )),
        )?;
    }
    registry.cleanup(
        "stats.v2-retention",
        3600,
        Arc::new(oteryn_stats::online::Retention { pool: pool.clone() }),
    )?;
    registry.cleanup(
        "stats.death-retention",
        3600,
        Arc::new(oteryn_stats::worker::DeathRetention { pool: pool.clone() }),
    )?;
    registry.cleanup(
        "stats.world-sample-retention",
        3600,
        Arc::new(oteryn_stats::worker::WorldSampleRetention { pool: pool.clone() }),
    )?;
    // Known consumers without an enabled handler must keep their queued work.
    // Unknown kinds still reach execute() and are permanently refused.
    for kind in [
        COMMERCE_REFUND_JOB,
        oteryn_payments::order_expiry::JOB_KIND,
        oteryn_payments::refund_policy::JOB_KIND,
        oteryn_payments::refund_policy::RECOVERY_JOB,
        oteryn_payments::stripe::Recovery::JOB,
        oteryn_payments::stripe::Reconciliation::JOB,
        "wallet.top_up",
        "email.password-reset",
        "email.verify",
        "email.account_exists",
        "operations.refresh-statistics",
        oteryn_notify::EMAIL_JOB,
        "operations.refresh-statistics",
        money_events::SCAN_JOB,
        observability_alerts::ALERT_JOB,
        observability_alerts::MAIL_JOB,
        "bazaar.authority",
        REMINDER_PUSH_JOB,
        oteryn_bazaar::PORTAL_NOTICE_JOB,
        "league.ingest",
        TournamentExpiry::JOB,
        "identity.email-change",
        "admin.control.expire",
        ENFORCEMENT_EXPIRY_JOB,
        ENFORCEMENT_ALARM_JOB,
        "referrals.process",
        "stats.poll",
        STATS_WATCHES_JOB,
        ENFORCEMENT_OVERDUE_JOB,
        "analytics.history",
        "support.ip-bans.expire",
        oteryn_identity::termination::retention_archive::JOB_KIND,
    ] {
        if !registry.handlers.contains_key(kind) {
            registry.disabled.push(kind.into());
        }
    }
    Ok(registry)
}

pub async fn run(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    // A closed connection must not end the worker, which polls every second.
    let pool = oteryn_db::tested_pool(&pool);
    let registry = configured(pool.clone()).await?;
    let shutdown = crate::shutdown_signal()?;
    tracing::info!("outbox worker started");
    run_until(pool, registry, shutdown, Duration::from_secs(15), || {}).await
}
impl Handler for oteryn_notify::Delivery {
    fn run<'a>(&'a self, job: &'a Job) -> HandlerFuture<'a> {
        Box::pin(async move {
            match Handler::deliver(self, job).await? {
                DeliveryOutcome::Complete => Ok(()),
                DeliveryOutcome::Deferred(_) => Err(NEWS_PORTAL_NOT_SERVING.into()),
                DeliveryOutcome::Rejected(error) => Err(error),
            }
        })
    }

    fn deliver<'a>(&'a self, job: &'a Job) -> DeliveryFuture<'a> {
        Box::pin(async move {
            match oteryn_notify::Delivery::deliver(self, job).await {
                Ok(oteryn_notify::Dispatch::Complete) => Ok(DeliveryOutcome::Complete),
                Ok(oteryn_notify::Dispatch::Deferred) => {
                    // Deferral clears the job's error, so report the wait here.
                    tracing::warn!(id = %job.id, "{NEWS_PORTAL_NOT_SERVING}; News email kept queued");
                    Ok(DeliveryOutcome::Deferred(None))
                }
                Ok(oteryn_notify::Dispatch::Unserved) => Err(NEWS_PORTAL_NOT_SERVING.to_owned()),
                Ok(oteryn_notify::Dispatch::Rejected) => Ok(DeliveryOutcome::Rejected(
                    "News email has no usable unsubscribe link".into(),
                )),
                Err(_) => Err("email delivery failed".to_owned()),
            }
        })
    }
}

pub(crate) const NEWS_PORTAL_NOT_SERVING: &str =
    "serving portal does not answer the unsubscribe probe";
impl Registry {
    /// Identity supplies account state before email delivery can be enabled.
    #[allow(dead_code)]
    pub fn notifications(&mut self, delivery: oteryn_notify::Delivery) -> Result<(), String> {
        self.register(oteryn_notify::EMAIL_JOB, Arc::new(delivery))
    }
}

impl Handler for oteryn_payments::refund_policy::Dispatch {
    fn run<'a>(&'a self, job: &'a Job) -> HandlerFuture<'a> {
        Box::pin(async move { self.deliver(job).await.map_err(|error| error.to_string()) })
    }

    fn deliver<'a>(&'a self, job: &'a Job) -> DeliveryFuture<'a> {
        Box::pin(async move {
            match self.deliver_job(job).await {
                Ok(oteryn_payments::refund_policy::Delivery::Complete) => {
                    Ok(DeliveryOutcome::Complete)
                }
                Ok(oteryn_payments::refund_policy::Delivery::Deferred) => {
                    Ok(DeliveryOutcome::Deferred(None))
                }
                Err(error) => Err(error.to_string()),
            }
        })
    }
}

impl Handler for oteryn_admin::commerce::RefundDelivery {
    fn run<'a>(&'a self, job: &'a Job) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.run(job)
                .await
                .map_err(|_| "refund delivery refused".to_owned())
        })
    }
}
impl Registry {
    /// Commerce supplies verified domain authority before refund dispatch is enabled.
    pub fn commerce_refunds(
        &mut self,
        delivery: oteryn_admin::commerce::RefundDelivery,
    ) -> Result<(), String> {
        self.register(COMMERCE_REFUND_JOB, Arc::new(delivery))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    include!("worker_tests.rs");
    include!("flag_boundary_tests.rs");

    #[test]
    fn reset_key_configuration_does_not_block_verification_delivery() -> TestResult {
        const CHILD: &str = "PORTAL_TEST_WORKER_RESET_KEY";
        const RESET_JOB: &str = "email.password-reset";
        if let Ok(phase) = std::env::var(CHILD) {
            return tokio::runtime::Runtime::new()?.block_on(async {
                let pool = PgPool::connect_lazy("postgres://localhost/unused")?;
                let registry = configured(pool).await?;
                assert!(registry.handlers.contains_key("email.verify"));
                assert!(registry.handlers.contains_key("email.account_exists"));
                assert_eq!(registry.handlers.contains_key(RESET_JOB), phase == "valid");
                assert_eq!(
                    registry.disabled.iter().any(|kind| kind == RESET_JOB),
                    phase != "valid"
                );
                assert_eq!(
                    oteryn_identity::reset::DeliveryKey::configured_for_browser().is_some(),
                    phase == "valid"
                );
                Ok(())
            });
        }
        let valid = "ab".repeat(32);
        for (phase, key) in [
            ("missing", None),
            ("malformed", Some("invalid")),
            ("valid", Some(valid.as_str())),
        ] {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command
                .args([
                    "--exact",
                    "worker::tests::reset_key_configuration_does_not_block_verification_delivery",
                ])
                .env_clear()
                .env(CHILD, phase)
                .env("OTERYN_ACCOUNT_PASSWORD_RESET", "true")
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test/")
                .env("OTERYN_SMTP_HOST", "smtp.example.test")
                .env("OTERYN_SMTP_USERNAME", "test")
                .env("OTERYN_SMTP_PASSWORD", "test")
                .env("OTERYN_SMTP_FROM", "portal@example.test")
                .env("OTERYN_MAIL_FROM", "portal@example.test");
            if let Some(key) = key {
                command.env("OTERYN_RESET_DELIVERY_KEY", key);
            }
            let result = command.output()?;
            assert!(
                result.status.success(),
                "{phase}: {} {}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        }
        Ok(())
    }

    #[test]
    fn postgres_stats_watches_pending_slot_survives_disable_and_resume() -> TestResult {
        const CHILD: &str = "PORTAL_TEST_STATS_WATCHES_PHASE";
        const JOB: &str = "stats.watches";
        if let Ok(phase) = std::env::var(CHILD) {
            return tokio::runtime::Runtime::new()?.block_on(async {
                let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
                let schema = std::env::var("PORTAL_TEST_STATS_WATCHES_SCHEMA")?;
                let options: sqlx::postgres::PgConnectOptions = url.parse()?;
                let pool = outbox::PgPoolOptions::new()
                    .connect_with(options.options([("search_path", schema)]))
                    .await?;
                let mut registry = configured(pool.clone()).await?;
                assert_eq!(registry.handlers.contains_key(JOB), phase != "off");
                assert_eq!(registry.schedules.contains_key(JOB), phase != "off");
                if phase == "schedule" {
                    registry.schedules.retain(|kind, _| kind == JOB);
                    registry.schedule(&pool).await?;
                } else {
                    assert_eq!(registry.batch(&pool).await?, usize::from(phase == "resume"));
                }
                Ok(())
            });
        }
        tokio::runtime::Runtime::new()?.block_on(async {
            let db = Database::new().await?.ok_or("PostgreSQL required")?;
            let mut slot = None;
            for (phase, state) in [("schedule", "pending"), ("off", "pending"), ("resume", "done")] {
                let result = std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", "worker::tests::postgres_stats_watches_pending_slot_survives_disable_and_resume", "--nocapture"])
                    .env(CHILD, phase)
                    .env("PORTAL_TEST_STATS_WATCHES_SCHEMA", &db.schema)
                    .env("APP_ENV", "testing")
                    .env("OTERYN_ENV", "testing")
                    .env("PORTAL_STATS_WATCHES_ENABLED", "true")
                    .env("PORTAL_STATS_WATCHES_G4_QUALIFIED", "true")
                    .env("PORTAL_PUBLIC_PROJECTIONS_ENABLED", "true")
                    .env("PORTAL_DEATHS_V2_INGEST_ENABLED", if phase == "off" { "false" } else { "true" })
                    .env("OTERYN_CHARACTER_PROFILES_ENABLED", "true")
                    .env("OTERYN_LCFA_ENABLED", "true")
                    .env("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY", "game-fixture")
                    .env("OTERYN_LCFA_SOURCE_AUTHORITY", "ownership-fixture")
                    .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "u".repeat(32))
                    .env("OTERYN_NOTIFY_UNSUBSCRIBE_URL", "https://portal.example.test/unsubscribe")
                    .output()?;
                assert!(
                    result.status.success(),
                    "{phase}: {}{}",
                    String::from_utf8_lossy(&result.stdout),
                    String::from_utf8_lossy(&result.stderr)
                );
                let (id, actual, attempts): (Uuid, String, i32) = outbox::query_as(
                    "SELECT id,state,attempts FROM outbox WHERE kind=$1",
                )
                .bind(JOB)
                .fetch_one(&db.pool)
                .await?;
                assert_eq!(actual, state, "{phase}");
                assert_eq!(attempts, i32::from(phase == "resume"), "{phase}");
                assert_eq!(*slot.get_or_insert(id), id);
            }
            db.close().await
        })
    }

    #[test]
    fn postgres_legacy_invitation_mail_survives_panel_disable() -> TestResult {
        const CHILD: &str = "PORTAL_TEST_LEGACY_INVITATION_PHASE";
        const TEST: &str = "worker::tests::postgres_legacy_invitation_mail_survives_panel_disable";
        const JOB: &str = oteryn_admin::rbac::staff::MAIL_JOB;
        if let Ok(phase) = std::env::var(CHILD) {
            return tokio::runtime::Runtime::new()?.block_on(async {
                let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
                let schema = std::env::var("PORTAL_TEST_LEGACY_INVITATION_SCHEMA")?;
                let options: sqlx::postgres::PgConnectOptions = url.parse()?;
                let pool = outbox::PgPoolOptions::new()
                    .connect_with(options.options([("search_path", schema)]))
                    .await?;
                let registry = configured(pool.clone()).await?;
                assert!(registry.handlers.contains_key("email.verify"));
                let enabled = phase == "resume";
                assert_eq!(registry.handlers.contains_key(JOB), enabled);
                assert_eq!(registry.batch(&pool).await?, usize::from(enabled));
                Ok(())
            });
        }
        tokio::runtime::Runtime::new()?.block_on(async {
            let _guard = oteryn_db::test_support::global_lock_guard().await?;
            let db = Database::new().await?.ok_or("PostgreSQL required")?;
            let mut tx = db.pool.begin().await?;
            let inviter: Uuid = query_scalar(
                "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
                 VALUES('inviter@example.invalid','fixture','active','en',now()) RETURNING id",
            )
            .fetch_one(&mut *tx).await?;
            let invitation: Uuid = query_scalar(
                "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at)
                 SELECT $1,'invited@example.invalid',id,'en',sha256('fixture'::bytea),now()+interval '1 day'
                 FROM roles WHERE key='support' RETURNING id",
            )
            .bind(inviter).fetch_one(&mut *tx).await?;
            let job = outbox::enqueue(
                &mut tx,
                JOB,
                &serde_json::json!({"invitation": invitation}).to_string(),
                &invitation.to_string(),
                OffsetDateTime::now_utc(),
                5,
            )
            .await?;
            tx.commit().await?;
            for (phase, flag, state, attempts) in [
                ("off", "false", "pending", 0),
                ("resume", "true", "done", 1),
            ] {
                if phase == "resume" {
                    // A pending delivery can become stale while the panel is paused.
                    query("UPDATE staff_invitations SET revoked_at=now() WHERE id=$1")
                        .bind(invitation).execute(&db.pool).await?;
                }
                let output = std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", TEST, "--nocapture"])
                    .env(CHILD, phase)
                    .env("PORTAL_TEST_LEGACY_INVITATION_SCHEMA", &db.schema)
                    .env("OTERYN_ENV", "testing")
                    .env("OTERYN_ADMIN_PANEL", flag)
                    .env("OTERYN_ADMIN_HOST", "staff.example.test")
                    .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
                    .env("OTERYN_MFA_KEY", "07".repeat(32))
                    .env("OTERYN_SMTP_HOST", "localhost")
                    .env("OTERYN_SMTP_TLS_MODE", "starttls")
                    .env("OTERYN_SMTP_PORT", "587")
                    .env("OTERYN_SMTP_USERNAME", "fixture")
                    .env("OTERYN_SMTP_PASSWORD", "fixture")
                    .env("OTERYN_SMTP_FROM", "portal@example.test")
                    .env("OTERYN_MAIL_FROM", "portal@example.test")
                    .output()?;
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(output.status.success() && stdout.contains("1 passed"),
                    "{phase}: {stdout}{}", String::from_utf8_lossy(&output.stderr));
                let actual: (String, i32) = outbox::query_as("SELECT state,attempts FROM outbox WHERE id=$1")
                    .bind(job).fetch_one(&db.pool).await?;
                assert_eq!(actual, (state.to_owned(), attempts));
            }
            db.close().await
        })
    }

    #[tokio::test]
    async fn admin_control_expiry_registration_follows_admin_control() -> TestResult {
        const CHILD: &str = "PORTAL_TEST_ADMIN_CONTROL_EXPIRY_CHILD";
        const JOB: &str = "admin.control.expire";
        let test = "worker::tests::admin_control_expiry_registration_follows_admin_control";
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        if std::env::var_os(CHILD).is_some() {
            let enabled = std::env::var("PORTAL_ADMIN_CONTROL_ENABLED").as_deref() == Ok("true");
            let pool = outbox::PgPoolOptions::new().connect_lazy(&url)?;
            let registry = configured(pool).await?;
            assert_eq!(registry.handlers.contains_key(JOB), enabled);
            assert_eq!(registry.schedules.get(JOB), enabled.then_some(&10));
            assert_eq!(registry.disabled.iter().any(|kind| kind == JOB), !enabled);
            return Ok(());
        }

        for enabled in ["false", "true"] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", test, "--nocapture"])
                .env_clear()
                .env(CHILD, "1")
                .env("OTERYN_ENV", "testing")
                .env("PORTAL_TEST_DATABASE_URL", &url)
                .env("PORTAL_ADMIN_CONTROL_ENABLED", enabled)
                .env("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED", "false")
                .output()?;
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "admin control {enabled}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn analytics_history_registration_follows_the_overview_flag() -> TestResult {
        const CHILD: &str = "PORTAL_TEST_ANALYTICS_HISTORY_CHILD";
        const JOB: &str = "analytics.history";
        let test = "worker::tests::analytics_history_registration_follows_the_overview_flag";
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        if let Ok(expected) = std::env::var(CHILD) {
            let expected = expected == "true";
            let pool = outbox::PgPoolOptions::new().connect_lazy(&url)?;
            let registry = configured(pool).await?;
            assert_eq!(registry.handlers.contains_key(JOB), expected);
            assert_eq!(registry.schedules.get(JOB), expected.then_some(&60));
            return Ok(());
        }

        for (console, overview, expected) in [
            ("true", "true", "true"),
            ("true", "false", "false"),
            ("false", "true", "false"),
        ] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", test, "--nocapture"])
                .env_clear()
                .env(CHILD, expected)
                .env("OTERYN_ENV", "testing")
                .env("PORTAL_TEST_DATABASE_URL", &url)
                .env("OTERYN_ADMIN_CONSOLE", console)
                .env("PORTAL_ADMIN_ANALYTICS_OVERVIEW_ENABLED", overview)
                .env("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED", "false")
                .output()?;
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "console {console}, overview {overview}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        Ok(())
    }

    #[test]
    fn configured_money_events_queue_and_deliver_notices_only_when_enabled() -> TestResult {
        const CHILD: &str = "PORTAL_TEST_MONEY_EVENTS_CHILD";
        let Ok(mode) = std::env::var(CHILD) else {
            for mode in ["on", "off", "default"] {
                let mut child = std::process::Command::new(std::env::current_exe()?);
                child
                    .args([
                        "--exact",
                        "worker::tests::configured_money_events_queue_and_deliver_notices_only_when_enabled",
                        "--nocapture",
                    ])
                    .env(CHILD, mode)
                    .env("OTERYN_WALLET_SENSITIVE_HOLD_HOURS", "24")
                    .env("OTERYN_SMTP_HOST", "localhost")
                    .env("OTERYN_SMTP_USERNAME", "test-sender")
                    .env("OTERYN_SMTP_PASSWORD", "test-password")
                    .env("OTERYN_SMTP_FROM", "security@example.test")
                    .env("OTERYN_MAIL_FROM", "portal@example.test")
                    .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test");
                match mode {
                    "on" => child.env("OTERYN_NOTIFY_MONEY_EVENTS", "true"),
                    "off" => child.env("OTERYN_NOTIFY_MONEY_EVENTS", "false"),
                    _ => child.env_remove("OTERYN_NOTIFY_MONEY_EVENTS"),
                };
                let output = child.output()?;
                assert!(
                    output.status.success(),
                    "money notice flag {mode}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return Ok(());
        };
        tokio::runtime::Runtime::new()?.block_on(money_events_worker(mode == "on"))
    }

    async fn money_events_worker(enabled: bool) -> TestResult {
        const SCAN: &str = "notify.money-events";
        let db = Database::new().await?.ok_or("PostgreSQL required")?;
        let buyer_email = "money-buyer@example.test";
        let buyer: Uuid = query_scalar(
            "INSERT INTO accounts (email,email_verified_at,password_hash,status,locale)
             VALUES ($1,now(),'test','active','en') RETURNING id",
        )
        .bind(buyer_email)
        .fetch_one(&db.pool)
        .await?;
        let listing: Uuid = query_scalar(
            "WITH seller AS (
                 INSERT INTO accounts (email,password_hash,status,locale)
                 VALUES ('money-seller@example.test','test','active','en') RETURNING id
             ), listing AS (
                 INSERT INTO bazaar_listings
                     (id,owner,kind,form,currency,price,accept_offers,state,ends_at,leader,leader_max,
                      reservation,tibia_funding,listing_deposit_tc)
                 SELECT uuidv7(),id,'character','auction','coins',101,false,'active',
                        now()-interval '1 minute',$1,200,uuidv7(),true,50 FROM seller
                 RETURNING id, leader, reservation, price
             )
             INSERT INTO bazaar_auction_payment_windows
                 (listing_id,buyer,reservation,price,original_reserve,deadline,forfeit_key)
             SELECT id,leader,reservation,price,20,now()+interval '71 hours',uuidv7() FROM listing
             RETURNING listing_id",
        )
        .bind(buyer)
        .fetch_one(&db.pool)
        .await?;
        query("INSERT INTO account_recovery_key_events (account_id,kind) VALUES ($1,'used')")
            .bind(buyer)
            .execute(&db.pool)
            .await?;

        let mut registry = configured(db.pool.clone()).await?;
        let capture = Arc::new(oteryn_notify::CaptureSender::default());
        let mut delivery = crate::sessions_http::delivery(db.pool.clone())?
            .ok_or("SMTP configuration must provide the shared consumer")?;
        delivery.sender = capture.clone();
        *registry
            .handlers
            .get_mut("notify.email")
            .ok_or("configured worker omitted the shared email consumer")? = Arc::new(delivery);

        registry.schedule(&db.pool).await?;
        let scheduled: bool = query_scalar("SELECT EXISTS (SELECT FROM outbox WHERE kind=$1)")
            .bind(SCAN)
            .fetch_one(&db.pool)
            .await?;
        let parked_scan = if enabled {
            None
        } else {
            Some(db.enqueue(SCAN, "previously-scheduled", 1).await?)
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            while registry.batch(&db.pool).await? != 0 {}
            Ok::<(), Box<dyn std::error::Error>>(())
        })
        .await??;

        let notices: Vec<(String, String, bool)> = outbox::query_as(
            "SELECT n.subject,n.body, m.delivered_at IS NOT NULL AND o.state IS NOT DISTINCT FROM 'done'
             FROM notifications n
             LEFT JOIN email_outbox m ON m.id=n.id
             LEFT JOIN outbox o ON o.idempotency_key=m.id::text AND o.kind='notify.email'
             WHERE n.account_id=$1 ORDER BY n.subject",
        )
        .bind(buyer)
        .fetch_all(&db.pool)
        .await?;
        let parked_state: Option<(String, i32)> =
            outbox::query_as("SELECT state,attempts FROM outbox WHERE id=$1")
                .bind(parked_scan)
                .fetch_optional(&db.pool)
                .await?;
        db.close().await?;

        let subjects = notices
            .iter()
            .map(|(subject, _, _)| subject.as_str())
            .collect::<Vec<_>>();
        let emails = capture.emails.lock().map_err(|e| e.to_string())?;
        if enabled {
            assert_eq!(
                subjects,
                ["Account recovery hold started", "Auction won — payment due"]
            );
            let payment_notice = notices[1].1.replace(['\u{2068}', '\u{2069}'], "");
            assert!(payment_notice.contains(&listing.to_string()));
            assert!(payment_notice.contains("81 TC"));
            assert_eq!(emails.len(), notices.len());
            for (subject, body, delivered) in &notices {
                assert!(delivered);
                let email = emails
                    .iter()
                    .find(|email| &email.subject == subject)
                    .ok_or("portal notice had no corresponding email")?;
                assert_eq!(email.recipient, buyer_email);
                assert_eq!(&email.text, body);
            }
        } else {
            assert!(notices.is_empty());
            assert!(emails.is_empty());
            assert_eq!(parked_state, Some(("pending".into(), 0)));
        }
        assert_eq!(scheduled, enabled);
        assert_eq!(registry.schedules.contains_key(SCAN), enabled);
        assert_eq!(registry.handlers.contains_key(SCAN), enabled);
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_during_lease_pool_setup_leaves_job_unclaimed() -> TestResult {
        let db = Database::new()
            .await?
            .ok_or("PostgreSQL required for outbox test")?;
        let id = db.enqueue("unclaimed", "shutdown-before-claim", 5).await?;
        let connecting = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let worker_pool = {
            let connecting = connecting.clone();
            let resume = resume.clone();
            let schema = db.schema.clone();
            let first = AtomicBool::new(true);
            outbox::PgPoolOptions::new()
                .after_connect(move |connection, _| {
                    let connecting = connecting.clone();
                    let resume = resume.clone();
                    let schema = schema.clone();
                    let first = first.swap(false, Ordering::Relaxed);
                    Box::pin(async move {
                        if first {
                            connecting.notify_one();
                            resume.notified().await;
                        }
                        query("SELECT set_config('search_path', $1, false)")
                            .bind(schema)
                            .execute(connection)
                            .await?;
                        Ok(())
                    })
                })
                .connect_lazy_with((*db.pool.connect_options()).clone())
        };
        let shutdown = async {
            connecting.notified().await;
            resume.notify_waiters();
        };
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            run_until(
                worker_pool.clone(),
                Registry::default(),
                shutdown,
                Duration::from_secs(15),
                || {},
            ),
        )
        .await?;
        worker_pool.close().await;
        let state: (String, i32) = sqlx::query_as("SELECT state, attempts FROM outbox WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
        db.close().await?;
        result?;
        assert_eq!(state, ("pending".into(), 0));
        Ok(())
    }

    #[tokio::test]
    async fn posting_limit_queries_use_account_indexes() -> TestResult {
        let db = Database::new()
            .await?
            .ok_or("PostgreSQL required for party plan test")?;
        let mut tx = db.pool.begin().await?;
        query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await?;
        let account = Uuid::now_v7();
        let active: Vec<String> = query_scalar(
            "EXPLAIN SELECT count(*) FROM pd_party_posts
             WHERE account_id=$1 AND status='active' AND expires_at>clock_timestamp()",
        )
        .bind(account)
        .fetch_all(&mut *tx)
        .await?;
        let recent: Vec<String> = query_scalar(
            "EXPLAIN SELECT count(*) FROM pd_party_posts
             WHERE account_id=$1 AND created_at>clock_timestamp()-interval '1 hour'",
        )
        .bind(account)
        .fetch_all(&mut *tx)
        .await?;
        tx.rollback().await?;
        db.close().await?;
        for plan in [active, recent] {
            assert!(
                plan.iter()
                    .any(|line| line.contains("Index Cond: (account_id =")),
                "posting limit has no account lookup: {plan:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn league_audit_retention_uses_cutoff_expression_index() -> TestResult {
        let db = Database::new()
            .await?
            .ok_or("PostgreSQL required for league plan test")?;
        let mut tx = db.pool.begin().await?;
        query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await?;
        let plan: Vec<String> = query_scalar(
            "EXPLAIN DELETE FROM league_audit WHERE ctid IN (
                 SELECT ctid FROM league_audit WHERE occurred_at_unix_ms / 1000 <= $1 LIMIT 256
             )",
        )
        .bind(1_700_000_000_i64)
        .fetch_all(&mut *tx)
        .await?;
        tx.rollback().await?;
        db.close().await?;
        assert!(
            plan.iter()
                .any(|line| line.contains("Index Cond:")
                    && line.contains("occurred_at_unix_ms / 1000")),
            "retention has no indexed cutoff: {plan:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn deletion_page_hides_request_during_game_restoration() -> TestResult {
        use axum::{Extension, body::Body, http::Request};
        use oteryn_identity::termination::{Config, Terminations};
        use sha2::{Digest, Sha256};
        use tower::ServiceExt;

        const CHILD: &str = "PORTAL_TEST_RESTORING_DELETION_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "worker::tests::deletion_page_hides_request_during_game_restoration",
                ])
                .env(CHILD, "1")
                .env("PORTAL_ACCOUNT_CLOSURE_ENABLED", "true")
                .env("PORTAL_ACCOUNT_TERMINATION_ENABLED", "true")
                .env("PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION", "3")
                .env("OTERYN_ENV", "testing")
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_LCFA_ENABLED", "true")
                .env("OTERYN_LCFA_SOURCE_AUTHORITY", "oteryn:portfolio")
                .status()?;
            assert!(status.success(), "deletion page subprocess: {status}");
            return Ok(());
        }
        let db = Database::new()
            .await?
            .ok_or("PostgreSQL required for deletion page test")?;
        let account: Uuid = query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES('restoration@example.test','test-only','active','en',now()) RETURNING id",
        )
        .fetch_one(&db.pool)
        .await?;
        let token = "a".repeat(64);
        query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                      idle_expires_at,absolute_expires_at)
             VALUES($1,$2,$3,'',now()+interval '5 minutes',now()+interval '10 minutes')",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(account)
        .bind("b".repeat(64))
        .execute(&db.pool)
        .await?;
        let terminations = Terminations::new(
            db.pool.clone(),
            Config {
                enabled: true,
                ..Config::default()
            },
            Arc::new(crate::account_lifecycle_http::TerminationBoundary),
        )?;
        let app = crate::account_lifecycle_http::configured_router(db.pool.clone(), terminations)
            .map_err(|error| error.to_string())?
            .layer(Extension(oteryn_web::Language::En));
        let get_page = || async {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/en/account/privacy/delete")
                        .header(
                            "cookie",
                            format!("{}={token}", oteryn_web::session::COOKIE_NAME),
                        )
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), 200);
            let body = axum::body::to_bytes(response.into_body(), 100_000).await?;
            Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(body.to_vec())?)
        };
        let available = get_page().await?;
        let termination: Uuid = query_scalar(
            "INSERT INTO account_terminations(account_id,scheduled_for)
             VALUES($1,now()+interval '14 days') RETURNING id",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
        let scheduled = get_page().await?;
        query("UPDATE account_terminations SET cancelled_at=now() WHERE id=$1")
            .bind(termination)
            .execute(&db.pool)
            .await?;
        // Cancelling the generation-1 closure advanced the lifecycle.
        query("INSERT INTO plat3_closure_lifecycle(account_id,generation) VALUES($1,2)")
            .bind(account)
            .execute(&db.pool)
            .await?;
        query(
            "INSERT INTO plat3_closure_work(termination_id,account_id,generation,close_operation_id,resolution)
             VALUES($1,$2,1,uuidv7(),'CANCEL')",
        )
        .bind(termination)
        .bind(account)
        .execute(&db.pool)
        .await?;
        let restoring = get_page().await?;
        db.close().await?;
        assert!(available.contains("action=\"/en/account/privacy/delete\""));
        assert!(scheduled.contains("action=\"/en/account/privacy/delete/cancel\""));
        assert!(restoring.contains("data-closure-game=\"restoration-pending\""));
        assert!(!restoring.contains("action=\"/en/account/privacy/delete\""));
        assert!(!restoring.contains("name=\"current_password\""));
        Ok(())
    }

    #[tokio::test]
    async fn idle_token_cleanup_avoids_history_scan() -> TestResult {
        let Some(db) = Database::new().await? else {
            return Ok(());
        };
        let account: Uuid = query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES ('plan@example.test','test-only','en') RETURNING id").fetch_one(&db.pool).await?;
        query("INSERT INTO account_email_tokens(token_hash,account_id,purpose,expires_at,created_at)
               SELECT sha256(i::text::bytea),$1,'verify_email',now()+interval '1 day',now()-interval '1 hour'
               FROM generate_series(1,20000) i").bind(account).execute(&db.pool).await?;
        query("ANALYZE account_email_tokens")
            .execute(&db.pool)
            .await?;
        let plan: Vec<String> = query_scalar(outbox::AssertSqlSafe(format!(
            "EXPLAIN ANALYZE {TOKEN_CLEANUP_SQL}"
        )))
        .fetch_all(&db.pool)
        .await?;
        db.close().await?;
        assert!(
            !plan
                .iter()
                .any(|line| line.contains("Seq Scan on account_email_tokens")
                    || line.contains("Rows Removed by Filter: 20000")),
            "idle cleanup scanned token history: {plan:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn completed_schedule_slots_are_pruned() -> TestResult {
        let Some(db) = Database::new().await? else {
            return Ok(());
        };
        outbox::schedule(&db.pool, "league.retention", 1).await?;
        let jobs = outbox::claim(&db.pool, 1, 60).await?;
        assert_eq!(jobs.len(), 1);
        assert!(outbox::finish(&db.pool, &jobs[0], None, false).await?);
        tokio::time::sleep(Duration::from_secs(1)).await;
        outbox::schedule(&db.pool, "league.retention", 1).await?;
        let counts = outbox::counts(&db.pool).await?;
        db.close().await?;
        assert_eq!(counts.pending, 1);
        assert_eq!(counts.done, 0, "obsolete completed schedule slot retained");
        Ok(())
    }
}
