//! Economy reads use the same locked cut as ingest and release results only after audit.
use super::super::*;
use crate::analytics::{now, purchased};
use sqlx::{Postgres, Transaction};

#[derive(Clone, Copy)]
struct ReadCut {
    start: u64,
    end: u64,
    now: u64,
}

#[derive(Debug)]
struct Watermark {
    observed: u64,
    cut: u64,
}

#[derive(Clone, sqlx::FromRow)]
struct WatermarkEvidence {
    observed: String,
    cut: String,
    epoch: String,
    active_epoch: String,
    privacy: String,
    privacy_floor: String,
    conflict: bool,
}

impl WatermarkEvidence {
    fn in_scope(self, privacy: &str, now: u64) -> Result<Option<Watermark>, sqlx::Error> {
        if self.conflict
            || self.epoch != self.active_epoch
            || self.privacy != privacy
            || self.privacy_floor != privacy
        {
            return Ok(None);
        }
        let observed = uint(&self.observed)?;
        let cut = uint(&self.cut)?;
        Ok((cut <= observed && observed <= now.saturating_add(2))
            .then_some(Watermark { observed, cut }))
    }
}

impl Watermark {
    fn covers(&self, read: ReadCut, observed: u64, baseline: u64) -> bool {
        self.observed >= read.now.saturating_sub(120)
            && self.cut >= read.end.max(observed).max(baseline)
    }
}

#[derive(serde::Serialize)]
pub(super) struct EconomyCell {
    pub(super) key: String,
    pub(super) state: String,
    pub(super) values: Vec<String>,
    pub(super) gap: String,
    pub(super) cut: String,
    pub(super) age: u64,
    pub(super) epoch: String,
    pub(super) revision: String,
}

pub(super) enum UnavailableReason {
    GameEvidence,
    GameReleaseDelay,
    PlatformReleaseDelay,
}

#[derive(serde::Serialize)]
pub(super) struct Group {
    pub(super) family: String,
    pub(super) source: &'static str,
    pub(super) columns: &'static str,
    pub(super) state: &'static str,
    #[serde(skip)]
    pub(super) unavailable_reason: Option<UnavailableReason>,
    pub(super) epoch: String,
    pub(super) revision: String,
    pub(super) cut: String,
    pub(super) age: u64,
    pub(super) last_update: Option<String>,
    #[serde(skip)]
    pub(super) cut_at: String,
    pub(super) cells: Vec<EconomyCell>,
}

pub(super) struct EconomyReadStore<'a> {
    pool: &'a PgPool,
    config: &'a Config,
}

impl<'a> EconomyReadStore<'a> {
    pub(super) fn new(pool: &'a PgPool, config: &'a Config) -> Self {
        Self { pool, config }
    }

    pub(super) async fn read(
        &self,
        request: Request,
        context: AuditContext,
        world: Option<Uuid>,
        start: u64,
        end: u64,
    ) -> Result<(Request, Vec<Group>, bool), StatusCode> {
        if !has_scope(request.extensions().get::<PlatformAnalytics>()) {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut tx = read_transaction(self.pool).await.map_err(unavailable)?;
        let now = now();
        let cut = ReadCut { start, end, now };
        let groups = self
            .groups(&mut tx, world, cut)
            .await
            .map_err(unavailable)?;
        let metadata = audit_metadata(world, cut, &self.config.privacy, &groups);
        let request = audit_read(tx, request, context, metadata).await?;
        Ok((request, groups, release_state(end, now).0))
    }

    async fn groups(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        world: Option<Uuid>,
        cut: ReadCut,
    ) -> Result<Vec<Group>, sqlx::Error> {
        let ReadCut { start, end, now } = cut;
        let (expired, released) = release_state(end, now);
        let mut groups = Vec::new();
        for (family, columns) in [
            (
                "economy_circulation_daily",
                "gold (end-of-day stock by location)",
            ),
            ("economy_flows_daily", "gold_in / gold_out"),
            ("economy_trades_daily", "trades / traded_gold"),
            (
                "economy_market_daily",
                "traded_units / traded_gold / offers_created / median_unit_price",
            ),
            ("economy_store_daily", "count / amount (currency units)"),
        ] {
            let mut group = Group {
                family: family.into(),
                source: "Game",
                columns,
                state: if expired { "expired" } else { "unavailable" },
                unavailable_reason: if expired {
                    None
                } else if released {
                    Some(UnavailableReason::GameEvidence)
                } else {
                    Some(UnavailableReason::GameReleaseDelay)
                },
                epoch: String::new(),
                revision: String::new(),
                cut: String::new(),
                age: 0,
                last_update: None,
                cut_at: String::new(),
                cells: Vec::new(),
            };
            if !expired
                && let Some(world) = world
                && let Some(watermark) = self.watermark(tx, family, world, now).await?
            {
                group.last_update = Some(timestamp(watermark.observed)?);
                if released {
                    self.load_group(tx, &mut group, world, cut, watermark)
                        .await?;
                }
            }
            groups.push(group);
        }
        let mut purchased = Group {
            unavailable_reason: (!expired && !released)
                .then_some(UnavailableReason::PlatformReleaseDelay),
            family: "purchased — Platform wallet ledger (all worlds)".into(),
            source: "Platform",
            columns: "credited top-ups / coins; paid amounts in minor units by payment currency",
            state: if expired {
                "expired"
            } else if released {
                "available"
            } else {
                "unavailable"
            },
            epoch: String::new(),
            revision: String::new(),
            cut: utc(&now.to_string()),
            cut_at: timestamp(now)?,
            age: 0,
            last_update: None,
            cells: Vec::new(),
        };
        if !expired && released {
            let aggregate = purchased::read_in(tx, start, end).await?;
            purchased.cells.push(purchased.cell(
                "purchased/coins".into(),
                "visible".into(),
                vec![aggregate.count, aggregate.coins],
            ));
            for paid in aggregate.paid {
                purchased.cells.push(purchased.cell(
                    format!("paid/{}/minor_units", paid.currency),
                    "visible".into(),
                    vec![paid.count, paid.minor_units],
                ));
            }
        }
        groups.push(purchased);
        Ok(groups)
    }

    async fn watermark(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        family: &str,
        world: Uuid,
        now: u64,
    ) -> Result<Option<Watermark>, sqlx::Error> {
        let evidence = sqlx::query_as::<_, WatermarkEvidence>(
            "SELECT w.observed::text, w.cut::text, w.epoch::text, f.epoch::text AS active_epoch,
                    w.privacy, f.privacy_floor, w.conflict
             FROM admin_analytics.watermarks w
             JOIN admin_analytics.fence f ON f.authority=w.authority
             WHERE w.authority=$1 AND w.family=$2 AND w.world=$3",
        )
        .bind(&self.config.authority)
        .bind(family)
        .bind(world)
        .fetch_optional(&mut **tx)
        .await?;
        match evidence {
            Some(evidence) => evidence.in_scope(&self.config.privacy, now),
            None => Ok(None),
        }
    }

    async fn load_group(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        group: &mut Group,
        world: Uuid,
        cut: ReadCut,
        watermark: Watermark,
    ) -> Result<(), sqlx::Error> {
        let start = cut.start.to_string();
        let evidence = sqlx::query(
            "SELECT b.epoch::text, b.revision::text, b.observed::text,
                    g.baseline_cut::text, b.generation
             FROM admin_analytics.subjects b
             JOIN admin_analytics.fence f
               ON f.authority=b.authority AND f.epoch=b.epoch AND f.active_generation=b.generation
             JOIN admin_analytics.generations g
               ON g.id=b.generation AND g.authority=f.authority AND g.epoch=f.epoch
               AND g.accepted_at IS NOT NULL
             WHERE b.authority=$1 AND b.family=$2 AND b.world=$3
               AND b.bucket_start=$4::text::numeric AND b.bucket_end=$5::text::numeric
               AND b.privacy=$6 AND f.privacy_floor=$6 AND NOT b.conflict AND NOT b.erased",
        )
        .bind(&self.config.authority)
        .bind(&group.family)
        .bind(world)
        .bind(&start)
        .bind(cut.end.to_string())
        .bind(&self.config.privacy)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(evidence) = evidence else {
            return Ok(());
        };
        let observed = uint(&evidence.try_get::<String, _>("observed")?)?;
        let baseline = uint(&evidence.try_get::<String, _>("baseline_cut")?)?;
        if !watermark.covers(cut, observed, baseline) {
            return Ok(());
        }

        let epoch: String = evidence.try_get("epoch")?;
        let revision: String = evidence.try_get("revision")?;
        let generation: Uuid = evidence.try_get("generation")?;
        let rows = sqlx::query(
            "SELECT key, state, values FROM admin_analytics.rows
             WHERE generation=$1 AND authority=$2 AND family=$3 AND world=$4
               AND bucket_start=$5::text::numeric AND epoch=$6::text::numeric
               AND revision=$7::text::numeric AND privacy=$8 AND bucket_end=$9::text::bigint
             ORDER BY key COLLATE \"C\" LIMIT 8193",
        )
        .bind(generation)
        .bind(&self.config.authority)
        .bind(&group.family)
        .bind(world)
        .bind(&start)
        .bind(&epoch)
        .bind(&revision)
        .bind(&self.config.privacy)
        .bind(cut.end.to_string())
        .fetch_all(&mut **tx)
        .await?;
        if rows.len() > 8192 {
            return Err(sqlx::Error::Protocol("economy row bound exceeded".into()));
        }
        group.epoch = epoch;
        group.revision = revision;
        group.cut = utc(&observed.to_string());
        group.cut_at = timestamp(observed)?;
        group.age = cut.now.saturating_sub(watermark.observed);
        group.cells = rows
            .into_iter()
            .map(|row| {
                let key = row.try_get("key")?;
                let state: String = row.try_get("state")?;
                let values = if matches!(state.as_str(), "visible" | "low_n") {
                    serde_json::from_value(row.try_get::<Value, _>("values")?)
                        .map_err(|e| sqlx::Error::Decode(Box::new(e)))?
                } else {
                    Vec::new()
                };
                Ok(group.cell(key, state, values))
            })
            .collect::<Result<_, sqlx::Error>>()?;
        group.state = "available";
        group.unavailable_reason = None;
        Ok(())
    }
}

impl Group {
    pub(super) fn cell(&self, key: String, state: String, values: Vec<String>) -> EconomyCell {
        let gap = if state == "incomplete" {
            format!(
                "{}: {key} source coverage not yet delivered by Game",
                self.family
            )
        } else {
            String::new()
        };
        EconomyCell {
            key,
            values,
            state,
            gap,
            cut: self.cut.clone(),
            age: self.age,
            epoch: self.epoch.clone(),
            revision: self.revision.clone(),
        }
    }
}

fn uint(value: &str) -> Result<u64, sqlx::Error> {
    wire::uint(value).map_err(|_| sqlx::Error::Protocol("invalid economy timestamp".into()))
}

fn timestamp(seconds: u64) -> Result<String, sqlx::Error> {
    i64::try_from(seconds)
        .ok()
        .and_then(|seconds| time::OffsetDateTime::from_unix_timestamp(seconds).ok())
        .and_then(|time| {
            time.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .ok_or_else(|| sqlx::Error::Protocol("invalid economy timestamp".into()))
}

fn audit_metadata(world: Option<Uuid>, cut: ReadCut, privacy: &str, groups: &[Group]) -> Value {
    let sources = groups
        .iter()
        .map(|group| {
            json!({
                "family": group.family,
                "state": group.state,
                "epoch": group.epoch,
                "revision": group.revision,
                "cut": group.cut,
                "age_seconds": group.age,
                "last_update": group.last_update,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "world": world,
        "start": cut.start,
        "end": cut.end,
        "privacy_policy_revision": privacy,
        "sources": sources,
    })
}

#[cfg(test)]
#[path = "economy_read_store_tests.rs"]
mod tests;

fn has_scope(scope: Option<&PlatformAnalytics>) -> bool {
    scope.is_some_and(|scope| scope.0)
}

fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

fn release_state(end: u64, now: u64) -> (bool, bool) {
    let expired = end
        .checked_add(wire::Family::EconomyCirculationDaily.retention())
        .is_none_or(|expiry| expiry <= now);
    let released = end.checked_add(86400).is_some_and(|release| release <= now);
    (expired, released)
}
