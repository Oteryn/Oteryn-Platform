//! Stored history of the signed analytics reads, and the staff refresh that fills it.
//! Every query runs through the console admission of the staff member who asked for it.
//! The worker reads verified answers and applies retention. It cannot issue a request.
use super::{Error, analytics::Analytics, monitoring::Phase2Result, stored::StoredChannel};
use crate::{
    control::{self, catalog, result_schema},
    rbac::CheckContext,
};
use oteryn_web::session::BrowserSession;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration as Wait,
};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

const OPERATION: &str = "analytics.query";
/// The console admits four live queries for one staff member. One stays free for other pages.
const IN_FLIGHT: i64 = 3;
/// How long one request keeps submitting before the staff member continues it.
const BUDGET: Wait = Wait::from_secs(20);
const PAUSE: Wait = Wait::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Form {
    PlayersOnline,
    PeakOnline,
    DailyPlayers,
    SessionLength,
    DroppedEvents,
    HouseOccupancy,
    Economy(Analytics),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Grain {
    Hour,
    Day,
}

impl Grain {
    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
        }
    }

    pub(super) const fn step(self) -> Duration {
        match self {
            Self::Hour => Duration::HOUR,
            Self::Day => Duration::DAY,
        }
    }

    pub(super) fn floor(self, at: OffsetDateTime) -> OffsetDateTime {
        let step = self.step().whole_seconds();
        at - Duration::nanoseconds(i64::from(at.nanosecond()))
            - Duration::seconds(at.unix_timestamp().rem_euclid(step))
    }
}

impl Form {
    pub(super) const ALL: [Self; 13] = [
        Self::PlayersOnline,
        Self::PeakOnline,
        Self::DailyPlayers,
        Self::SessionLength,
        Self::DroppedEvents,
        Self::Economy(Analytics::GoldSupply),
        Self::Economy(Analytics::GoldSourcesSinks),
        Self::Economy(Analytics::ItemSupply),
        Self::Economy(Analytics::MarketPrice),
        Self::Economy(Analytics::MarketVolume),
        Self::Economy(Analytics::NpcTrade),
        Self::HouseOccupancy,
        Self::Economy(Analytics::TopWealth),
    ];

    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::PlayersOnline => "players_online",
            Self::PeakOnline => "ccu_peak",
            Self::DailyPlayers => "dau",
            Self::SessionLength => "session_length",
            Self::DroppedEvents => "queue_drops",
            Self::HouseOccupancy => "house_occupancy",
            Self::Economy(query) => query.id(),
        }
    }

    pub(super) const fn activity(self) -> bool {
        !matches!(self, Self::HouseOccupancy | Self::Economy(_))
    }

    pub(super) const fn grain(self) -> Grain {
        match self {
            Self::PlayersOnline => Grain::Hour,
            _ => Grain::Day,
        }
    }

    /// Game answers these from its current state, for the current day alone.
    pub(super) const fn snapshot(self) -> bool {
        matches!(
            self,
            Self::HouseOccupancy
                | Self::Economy(
                    Analytics::GoldSupply | Analytics::ItemSupply | Analytics::TopWealth
                )
        )
    }

    /// Fields that name a row inside its bucket.
    pub(super) const fn labels(self) -> &'static [&'static str] {
        match self {
            Self::Economy(Analytics::GoldSourcesSinks) => &["source"],
            Self::Economy(
                Analytics::ItemSupply | Analytics::MarketPrice | Analytics::MarketVolume,
            ) => &["item_type_id"],
            Self::Economy(Analytics::NpcTrade) => &["npc_type_id", "item_type_id"],
            Self::Economy(Analytics::TopWealth) => &["rank", "analytics_actor_id"],
            _ => &[],
        }
    }

    /// Decimal fields that the overview charts.
    pub(super) const fn metrics(self) -> &'static [&'static str] {
        match self {
            Self::HouseOccupancy => &["occupied", "total"],
            Self::Economy(Analytics::GoldSourcesSinks) => &["minted_gold", "burned_gold"],
            Self::Economy(Analytics::ItemSupply) => &["quantity"],
            Self::Economy(Analytics::MarketPrice) => &[
                "median_unit_price_gold",
                "min_unit_price_gold",
                "max_unit_price_gold",
            ],
            Self::Economy(Analytics::MarketVolume) => &["gold_volume", "quantity", "trade_count"],
            Self::Economy(Analytics::NpcTrade) => &[
                "gold_paid_to_npc",
                "gold_received_from_npc",
                "items_bought_from_npc",
                "items_sold_to_npc",
            ],
            Self::Economy(Analytics::GoldSupply | Analytics::TopWealth) => &["gold"],
            _ => &["value"],
        }
    }

    /// Hourly activity follows the 30 days of raw activity evidence. Daily totals
    /// may stay for 400 days. Rows about single actors or every item type stay short.
    const fn retention_days(self) -> i32 {
        match self {
            Self::PlayersOnline | Self::Economy(Analytics::ItemSupply | Analytics::TopWealth) => 30,
            _ => 400,
        }
    }

    /// Per item and per NPC rows multiply quickly against the 10,000 row limit.
    const fn window_days(self) -> i64 {
        match self {
            Self::Economy(Analytics::MarketVolume | Analytics::NpcTrade) => 7,
            _ => 30,
        }
    }

    /// The query for this moment. An activity range ends at the last finished
    /// bucket; Game still counts the open one.
    pub(super) fn params(self, item_type: Option<u32>, now: OffsetDateTime) -> Option<Value> {
        let grain = self.grain();
        let current = grain.floor(now.to_offset(time::UtcOffset::UTC));
        let (from, to) = if self.snapshot() {
            (current, current + grain.step())
        } else if self.activity() {
            (current - Duration::days(self.window_days()), current)
        } else {
            let to = current + grain.step();
            (to - Duration::days(self.window_days()), to)
        };
        let filters = match self {
            Self::Economy(Analytics::MarketPrice) => json!({ "item_type_id": item_type? }),
            Self::Economy(Analytics::TopWealth) => json!({ "limit": 25 }),
            _ => json!({}),
        };
        Some(json!({
            "query_id": self.id(), "params": filters, "grain": grain.id(),
            "from": from.format(&Rfc3339).ok()?, "to": to.format(&Rfc3339).ok()?,
        }))
    }
}

/// One verified answer, split into the buckets of its own range.
#[derive(Debug)]
struct Answer {
    form: Form,
    from: OffsetDateTime,
    to: OffsetDateTime,
    item_type: String,
    buckets: BTreeMap<OffsetDateTime, Vec<Value>>,
    completeness: String,
    revision: String,
    watermark: Option<OffsetDateTime>,
}

fn stamp(value: &Value) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value.as_str()?, &Rfc3339).ok()
}

impl Answer {
    /// The caller verified the signature. This checks the body against the request
    /// again and refuses a bucket outside the range, off the grain or repeated.
    fn read(params: &Value, value: &Value, completed: OffsetDateTime) -> Option<Self> {
        let id = params["query_id"].as_str()?;
        let form = Form::ALL.into_iter().find(|form| form.id() == id)?;
        let version = result_schema::request_version(OPERATION, params);
        if params["grain"].as_str() != Some(form.grain().id())
            || !result_schema::valid_operation_result(OPERATION, version, params, value)
        {
            return None;
        }
        let (from, to) = (stamp(&params["from"])?, stamp(&params["to"])?);
        let mut buckets = BTreeMap::<_, Vec<Value>>::new();
        let mut named = BTreeSet::new();
        for row in value["rows"].as_array()? {
            let bucket = match form {
                Form::Economy(Analytics::TopWealth) => from,
                Form::HouseOccupancy | Form::Economy(_) => stamp(&row["bucket_start"])?,
                _ => stamp(&row["bucket"])?,
            };
            let name: Vec<_> = form
                .labels()
                .iter()
                .map(|key| row[*key].to_string())
                .collect();
            if bucket < from
                || bucket >= to
                || form.grain().floor(bucket) != bucket
                || !named.insert((bucket, name))
            {
                return None;
            }
            buckets.entry(bucket).or_default().push(row.clone());
        }
        Some(Self {
            form,
            from,
            to,
            item_type: match form {
                Form::Economy(Analytics::MarketPrice) => {
                    params["params"]["item_type_id"].as_u64()?.to_string()
                }
                _ => String::new(),
            },
            buckets,
            completeness: value["completeness"].as_str()?.to_owned(),
            revision: value["metric_revision"].as_str()?.to_owned(),
            watermark: stamp(&value["watermark"]).filter(|at| *at <= completed),
        })
    }
}

/// Takes the item out of flight once. A later answer replaces its whole range, so a
/// bucket that Game no longer reports becomes a gap. An answer without any evidence
/// measured nothing and leaves the earlier buckets as they were.
async fn keep(
    pool: &PgPool,
    refresh: Uuid,
    request: Uuid,
    world: &str,
    answer: Answer,
    completed: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let id = answer.form.id();
    let taken = sqlx::query(
        "UPDATE admin_control_analytics_refresh_items
         SET state='stored', changed_at=clock_timestamp(), completeness=$4,
             metric_revision=$5, watermark=$6, observed_at=$7
         WHERE refresh_id=$1 AND query_id=$2 AND request_id=$3 AND state='sent'",
    )
    .bind(refresh)
    .bind(id)
    .bind(request)
    .bind(&answer.completeness)
    .bind(&answer.revision)
    .bind(answer.watermark)
    .bind(completed)
    .execute(&mut *tx)
    .await?;
    if taken.rows_affected() == 1
        && !(answer.buckets.is_empty() && answer.completeness == "UNKNOWN")
    {
        sqlx::query(
            "DELETE FROM admin_control_analytics_buckets
             WHERE world_id=$1 AND query_id=$2 AND grain=$3 AND item_type=$4
               AND bucket>=$5 AND bucket<$6",
        )
        .bind(world)
        .bind(id)
        .bind(answer.form.grain().id())
        .bind(&answer.item_type)
        .bind(answer.from)
        .bind(answer.to)
        .execute(&mut *tx)
        .await?;
        let (buckets, rows): (Vec<_>, Vec<_>) = answer
            .buckets
            .into_iter()
            .map(|(bucket, rows)| (bucket, Value::Array(rows)))
            .unzip();
        sqlx::query(
            "INSERT INTO admin_control_analytics_buckets
             (world_id,query_id,grain,item_type,bucket,rows,request_id,completeness,
              metric_revision,watermark,observed_at)
             SELECT $1,$2,$3,$4,fresh.bucket,fresh.rows,$7,$8,$9,$10,$11
             FROM unnest($5::timestamptz[],$6::jsonb[]) AS fresh(bucket,rows)",
        )
        .bind(world)
        .bind(id)
        .bind(answer.form.grain().id())
        .bind(&answer.item_type)
        .bind(buckets)
        .bind(rows)
        .bind(request)
        .bind(&answer.completeness)
        .bind(&answer.revision)
        .bind(answer.watermark)
        .bind(completed)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// Ends an item without an answer. The code names what refused it.
async fn end(
    pool: &PgPool,
    refresh: Uuid,
    query: &str,
    state: &str,
    code: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE admin_control_analytics_refresh_items
         SET state=$3, code=$4, changed_at=clock_timestamp()
         WHERE refresh_id=$1 AND query_id=$2 AND state IN ('sending','sent')",
    )
    .bind(refresh)
    .bind(query)
    .bind(state)
    .bind(code)
    .execute(pool)
    .await?;
    Ok(())
}

/// Reads the answers of the queries in flight and keeps the verified ones.
async fn collect(channel: &StoredChannel, pool: &PgPool, refresh: Uuid) -> Result<(), Error> {
    let sent: Vec<(Uuid, String, String, Uuid, bool)> = sqlx::query_as(
        "SELECT r.actor, r.world_id, i.query_id, i.request_id,
                i.changed_at < clock_timestamp()-interval '90 seconds'
         FROM admin_control_analytics_refresh_items i
         JOIN admin_control_analytics_refreshes r ON r.id=i.refresh_id
         WHERE i.refresh_id=$1 AND i.state='sent' ORDER BY i.position",
    )
    .bind(refresh)
    .fetch_all(pool)
    .await?;
    for (actor, world, query, request, overdue) in sent {
        let refused = match channel.phase2_result(actor, OPERATION, request).await {
            Ok(Phase2Result::Pending) => continue,
            Ok(Phase2Result::Succeeded {
                target,
                params,
                value,
                completed,
                ..
            }) => {
                let answer = Answer::read(&params, &value, completed).filter(|answer| {
                    answer.form.id() == query
                        && target.world_id.as_deref() == Some(world.as_str())
                        && result_schema::matches_detail_target(OPERATION, &target, &value)
                });
                if let Some(answer) = answer {
                    keep(pool, refresh, request, &world, answer, completed).await?;
                    continue;
                }
                Some("PLATFORM_RESULT_REFUSED".to_owned())
            }
            Ok(Phase2Result::Refused) => Some("PLATFORM_RESULT_REFUSED".to_owned()),
            Ok(Phase2Result::Unavailable) => channel
                .phase2_refusal(actor, OPERATION, request)
                .await
                .unwrap_or_default(),
            Err(_) => None,
        };
        match refused {
            Some(code) => end(pool, refresh, &query, "refused", &code).await?,
            // A request lives for 60 seconds. A lost agent leaves no answer behind.
            None if overdue => end(pool, refresh, &query, "expired", "NO_ANSWER").await?,
            None => {}
        }
    }
    Ok(())
}

/// Closes a refresh that has nothing left to do or ran past its limit.
async fn close(pool: &PgPool, refresh: Uuid) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let done: Option<bool> = sqlx::query_scalar(
        "SELECT closed_at IS NOT NULL OR expires_at<=clock_timestamp() OR NOT EXISTS (
             SELECT 1 FROM admin_control_analytics_refresh_items i
             WHERE i.refresh_id=r.id AND i.state IN ('waiting','sending','sent'))
         FROM admin_control_analytics_refreshes r WHERE r.id=$1 FOR UPDATE",
    )
    .bind(refresh)
    .fetch_optional(&mut *tx)
    .await?;
    let done = done.unwrap_or(true);
    if done {
        sqlx::query(
            "UPDATE admin_control_analytics_refresh_items
             SET state='expired', code='NO_ANSWER', changed_at=clock_timestamp()
             WHERE refresh_id=$1 AND state IN ('waiting','sending','sent')",
        )
        .bind(refresh)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE admin_control_analytics_refreshes SET closed_at=clock_timestamp()
             WHERE id=$1 AND closed_at IS NULL",
        )
        .bind(refresh)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(done)
}

/// The forms of the agent's own signed catalog, when it sent one in the last day.
async fn catalog_forms(
    pool: &PgPool,
    world: &str,
) -> Result<Option<BTreeSet<String>>, sqlx::Error> {
    let metrics = sqlx::query_scalar::<_, Option<Value>>(
        "SELECT a.payload->'result'->'metrics' FROM admin_control_requests r
         JOIN admin_control_results a ON a.request_id=r.request_id AND a.agent_id=r.agent_id
         JOIN admin_control_agents g ON g.agent_id=a.agent_id AND $1=ANY(g.served_worlds)
         WHERE r.operation='analytics.catalog' AND r.operation_version=1
           AND r.status='succeeded' AND a.status='succeeded'
           AND a.received_at>clock_timestamp()-interval '24 hours'
         ORDER BY a.received_at DESC, a.result_id DESC LIMIT 1",
    )
    .bind(world)
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(metrics.and_then(|metrics| {
        Some(
            metrics
                .as_array()?
                .iter()
                .filter_map(|metric| Some(metric["query_id"].as_str()?.to_owned()))
                .collect(),
        )
    }))
}

/// Worlds that a connected agent serves for one version of the query.
pub(super) async fn worlds(
    channel: &StoredChannel,
    version: i32,
) -> Result<BTreeSet<String>, Error> {
    Ok(channel
        .phase2_targets_at(OPERATION, version)
        .await?
        .into_iter()
        .filter_map(|target| target.world_id)
        .collect())
}

/// Opens a refresh of every form the agent offers, or finds the open one.
/// `None` means that another staff member is refreshing this World.
async fn open(
    channel: &StoredChannel,
    pool: &PgPool,
    actor: Uuid,
    world: &str,
    item_type: Option<u32>,
) -> Result<Option<Uuid>, Error> {
    let mut offered = BTreeSet::new();
    for version in [catalog::PHASE2_VERSION, catalog::ACTIVITY_VERSION] {
        if worlds(channel, version).await?.contains(world) {
            offered.insert(version);
        }
    }
    if offered.is_empty() {
        return Err(Error::Unavailable);
    }
    let listed = catalog_forms(pool, world).await?;
    let stale: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM admin_control_analytics_refreshes WHERE world_id=$1 AND closed_at IS NULL",
    )
    .bind(world)
    .fetch_optional(pool)
    .await?;
    if let Some(stale) = stale {
        close(pool, stale).await?;
    }
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let fresh: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO admin_control_analytics_refreshes(actor,world_id,expires_at)
         VALUES ($1,$2,clock_timestamp()+interval '10 minutes')
         ON CONFLICT (world_id) WHERE closed_at IS NULL DO NOTHING RETURNING id",
    )
    .bind(actor)
    .bind(world)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(fresh) = fresh else {
        tx.rollback().await?;
        return Ok(sqlx::query_scalar(
            "SELECT id FROM admin_control_analytics_refreshes
             WHERE world_id=$1 AND actor=$2 AND closed_at IS NULL",
        )
        .bind(world)
        .bind(actor)
        .fetch_optional(pool)
        .await?);
    };
    let now = OffsetDateTime::now_utc();
    for (position, form) in (0_i16..).zip(Form::ALL) {
        let Some(params) = form.params(item_type, now) else {
            continue;
        };
        let served = offered.contains(&result_schema::request_version(OPERATION, &params))
            && listed
                .as_ref()
                .is_none_or(|listed| listed.contains(form.id()));
        sqlx::query(
            "INSERT INTO admin_control_analytics_refresh_items
             (refresh_id,query_id,position,params,state,code) VALUES ($1,$2,$3,$4,$5,$6)",
        )
        .bind(fresh)
        .bind(form.id())
        .bind(position)
        .bind(params)
        .bind(if served { "waiting" } else { "skipped" })
        .bind((!served).then_some("NOT_OFFERED"))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Some(fresh))
}

/// Takes the next waiting form while the refresh is below its share of live queries.
/// A form left in `sending` by a lost request returns to the queue once that
/// request can no longer be live.
async fn next(pool: &PgPool, refresh: Uuid) -> Result<Option<(String, Value)>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    sqlx::query("SELECT 1 FROM admin_control_analytics_refreshes WHERE id=$1 FOR UPDATE")
        .bind(refresh)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE admin_control_analytics_refresh_items
         SET state='waiting', changed_at=clock_timestamp()
         WHERE refresh_id=$1 AND state='sending'
           AND changed_at<clock_timestamp()-interval '90 seconds'",
    )
    .bind(refresh)
    .execute(&mut *tx)
    .await?;
    let taken = sqlx::query_as(
        "UPDATE admin_control_analytics_refresh_items
         SET state='sending', changed_at=clock_timestamp()
         WHERE refresh_id=$1 AND query_id=(
             SELECT query_id FROM admin_control_analytics_refresh_items
             WHERE refresh_id=$1 AND state='waiting' ORDER BY position LIMIT 1)
           AND (SELECT count(*) FROM admin_control_analytics_refresh_items
                WHERE refresh_id=$1 AND state IN ('sending','sent')) < $2
         RETURNING query_id, params",
    )
    .bind(refresh)
    .bind(IN_FLIGHT)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(taken)
}

async fn sent(
    pool: &PgPool,
    refresh: Uuid,
    query: &str,
    request: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE admin_control_analytics_refresh_items
         SET state=CASE WHEN $3::uuid IS NULL THEN 'waiting' ELSE 'sent' END,
             request_id=$3, changed_at=clock_timestamp()
         WHERE refresh_id=$1 AND query_id=$2 AND state='sending'",
    )
    .bind(refresh)
    .bind(query)
    .bind(request)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Progress {
    Finished,
    Running,
    Busy,
}

/// Issues the whole set for one World as this staff member. Admission checks the
/// session, MFA and grant again for each query, and only a `Form` can be sent.
pub(super) async fn refresh(
    channel: &StoredChannel,
    pool: &PgPool,
    actor: CheckContext,
    session: &BrowserSession,
    world: &str,
    item_type: Option<u32>,
) -> Result<Progress, Error> {
    let Some(id) = open(channel, pool, actor.account, world, item_type).await? else {
        return Ok(Progress::Busy);
    };
    let started = tokio::time::Instant::now();
    loop {
        collect(channel, pool, id).await?;
        if close(pool, id).await? {
            return Ok(Progress::Finished);
        }
        if started.elapsed() >= BUDGET {
            return Ok(Progress::Running);
        }
        if let Some((query, params)) = next(pool, id).await? {
            let target = control::Target {
                world_id: Some(world.to_owned()),
                ..control::Target::default()
            };
            match channel
                .submit_phase2(actor, session, OPERATION, target, params)
                .await
            {
                Ok(request) => {
                    sent(pool, id, &query, Some(request)).await?;
                    continue;
                }
                // The actor may have four live queries, or the agent went away.
                Err(Error::Unavailable) => sent(pool, id, &query, None).await?,
                Err(Error::Invalid | Error::Read(_)) => {
                    end(pool, id, &query, "refused", "PLATFORM_INVALID").await?;
                }
                Err(error) => {
                    sent(pool, id, &query, None).await?;
                    return Err(error);
                }
            }
        }
        tokio::time::sleep(PAUSE).await;
    }
}

/// Worker job: verified answers of open refreshes, then retention.
#[derive(Debug)]
pub struct AnalyticsHistory {
    pub(super) pool: PgPool,
    pub(super) channel: Option<StoredChannel>,
}

impl AnalyticsHistory {
    pub fn enabled() -> bool {
        catalog::analytics_overview_enabled()
            && std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() == Ok("true")
    }

    /// Without the console's channel settings the job applies retention alone.
    pub fn configured(pool: PgPool) -> Self {
        let channel = StoredChannel::configured(pool.clone())
            .inspect_err(|_| {
                tracing::warn!("analytics history runs retention only: channel not configured");
            })
            .ok();
        Self { pool, channel }
    }

    pub(super) async fn run(&self) -> Result<(), Error> {
        if let Some(channel) = &self.channel {
            let open: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM admin_control_analytics_refreshes
                 WHERE closed_at IS NULL ORDER BY created_at LIMIT 32",
            )
            .fetch_all(&self.pool)
            .await?;
            for refresh in open {
                collect(channel, &self.pool, refresh).await?;
                close(&self.pool, refresh).await?;
            }
        }
        purge(&self.pool).await?;
        Ok(())
    }
}

async fn purge(pool: &PgPool) -> Result<(), sqlx::Error> {
    for form in Form::ALL {
        sqlx::query(
            "DELETE FROM admin_control_analytics_buckets b USING (
                 SELECT world_id,query_id,grain,item_type,bucket
                 FROM admin_control_analytics_buckets
                 WHERE query_id=$1 AND bucket<clock_timestamp()-make_interval(days=>$2)
                 ORDER BY bucket LIMIT 5000) old
             WHERE (b.world_id,b.query_id,b.grain,b.item_type,b.bucket)
                 =(old.world_id,old.query_id,old.grain,old.item_type,old.bucket)",
        )
        .bind(form.id())
        .bind(form.retention_days())
        .execute(pool)
        .await?;
    }
    sqlx::query(
        "DELETE FROM admin_control_analytics_refreshes WHERE id IN (
             SELECT id FROM admin_control_analytics_refreshes
             WHERE closed_at<clock_timestamp()-interval '30 days'
             ORDER BY closed_at LIMIT 1000)",
    )
    .execute(pool)
    .await?;
    Ok(())
}

impl oteryn_db::outbox::Cleanup for AnalyticsHistory {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move {
            if !Self::enabled() {
                return Ok(());
            }
            self.run().await.map_err(|error| error.to_string())
        })
    }
}

/// A stored bucket with its own evidence.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct Bucket {
    pub(super) bucket: OffsetDateTime,
    pub(super) rows: Value,
    pub(super) completeness: String,
    pub(super) metric_revision: String,
    pub(super) watermark: Option<OffsetDateTime>,
    pub(super) observed_at: OffsetDateTime,
}

/// The newest `limit` buckets of one form in `[from, to)`, in time order.
pub(super) async fn buckets(
    pool: &PgPool,
    world: &str,
    form: Form,
    item_type: &str,
    (from, to): (OffsetDateTime, OffsetDateTime),
    limit: i64,
) -> Result<Vec<Bucket>, sqlx::Error> {
    let mut found: Vec<Bucket> = sqlx::query_as(
        "SELECT bucket,rows,completeness,metric_revision,watermark,observed_at
         FROM admin_control_analytics_buckets
         WHERE world_id=$1 AND query_id=$2 AND grain=$3 AND item_type=$4
           AND bucket>=$5 AND bucket<$6
         ORDER BY bucket DESC LIMIT $7",
    )
    .bind(world)
    .bind(form.id())
    .bind(form.grain().id())
    .bind(item_type)
    .bind(from)
    .bind(to)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    found.reverse();
    Ok(found)
}

/// What the newest refresh that included a form came to.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct Latest {
    pub(super) query_id: String,
    pub(super) state: String,
    pub(super) code: Option<String>,
    pub(super) completeness: Option<String>,
    pub(super) watermark: Option<OffsetDateTime>,
    pub(super) changed_at: OffsetDateTime,
}

pub(super) async fn latest(pool: &PgPool, world: &str) -> Result<Vec<Latest>, sqlx::Error> {
    sqlx::query_as(
        "SELECT DISTINCT ON (i.query_id)
             i.query_id,i.state,i.code,i.completeness,i.watermark,i.changed_at
         FROM admin_control_analytics_refresh_items i
         JOIN admin_control_analytics_refreshes r ON r.id=i.refresh_id
         WHERE r.world_id=$1 ORDER BY i.query_id,r.created_at DESC,r.id DESC",
    )
    .bind(world)
    .fetch_all(pool)
    .await
}

/// The open refresh of a World: who asked for it, finished and total forms.
pub(super) async fn running(
    pool: &PgPool,
    world: &str,
) -> Result<Option<(Uuid, i64, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.actor, count(*) FILTER (WHERE i.state NOT IN ('waiting','sending','sent')),
                count(*)
         FROM admin_control_analytics_refreshes r
         JOIN admin_control_analytics_refresh_items i ON i.refresh_id=r.id
         WHERE r.world_id=$1 AND r.closed_at IS NULL AND r.expires_at>clock_timestamp()
         GROUP BY r.id",
    )
    .bind(world)
    .fetch_optional(pool)
    .await
}

/// Worlds with stored history. They stay visible while their agent is away.
pub(super) async fn stored_worlds(pool: &PgPool) -> Result<BTreeSet<String>, sqlx::Error> {
    Ok(
        sqlx::query_scalar("SELECT DISTINCT world_id FROM admin_control_analytics_buckets")
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect(),
    )
}

/// Item types with a stored price history, lowest first.
pub(super) async fn price_items(pool: &PgPool, world: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT item_type FROM admin_control_analytics_buckets
         WHERE world_id=$1 AND query_id='market_price_series' ORDER BY item_type LIMIT 100",
    )
    .bind(world)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
#[path = "analytics_history_tests.rs"]
mod tests;
