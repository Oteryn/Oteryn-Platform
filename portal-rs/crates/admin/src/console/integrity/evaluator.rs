use super::*;
use std::collections::BTreeMap;
use time::{Duration, format_description::well_known::Rfc3339};

#[derive(Debug)]
pub struct IntegrityEvaluation {
    pub pool: PgPool,
}

impl IntegrityEvaluation {
    pub fn enabled() -> bool {
        control_enabled() && std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() == Ok("true")
    }
}

impl oteryn_db::outbox::Cleanup for IntegrityEvaluation {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move {
            if !Self::enabled() {
                return Ok(());
            }
            evaluate(&self.pool, super::super::integrity::account_flags_enabled())
                .await
                .map_err(|error| error.to_string())
        })
    }
}

#[derive(Debug, PartialEq)]
enum Outcome {
    NoData,
    Observed(i32),
}

impl Outcome {
    fn record(&self) -> (&'static str, i32) {
        match *self {
            Self::NoData => ("no_data", 0),
            Self::Observed(0) => ("clear", 0),
            Self::Observed(count) => ("hit", count),
        }
    }
}

fn window_start(now: OffsetDateTime, days: i32) -> OffsetDateTime {
    // Midnight UTC; larger windows have fixed boundaries across worker retries.
    let width = Duration::days(i64::from(days)).whole_seconds();
    now - Duration::seconds(now.unix_timestamp().rem_euclid(width))
        - Duration::nanoseconds(i64::from(now.nanosecond()))
}

/// Upper bound on accounts one evaluation names; `hit_count` keeps the full count.
/// Accounts not yet flagged for the rule version and window come first, so later
/// evaluations of the window reach the accounts an earlier batch left out.
const FLAG_LIMIT: i64 = 100;

/// `flags` lets active account rules record account flags. A flag only marks the
/// account: nothing here blocks, suspends, revokes sessions or changes balances.
pub(super) async fn evaluate(pool: &PgPool, flags: bool) -> Result<(), sqlx::Error> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM admin_integrity_rules WHERE archived_at IS NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    let mut first_error = None;
    for id in ids {
        if let Err(error) = evaluate_rule(pool, id, flags).await {
            tracing::warn!(rule_id = %id, %error, "integrity rule evaluation failed");
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

async fn evaluate_rule(pool: &PgPool, id: Uuid, flags: bool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await?;
    let Some(rule) = lock_rule(&mut tx, id).await?.filter(Rule::editable) else {
        return Ok(());
    };
    let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let start = window_start(now, rule.config.0.window_days);
    let mode = if rule.promoted_at.is_some() {
        "active"
    } else {
        "shadow"
    };
    let eligible_from = start.max(rule.promoted_at.unwrap_or(rule.created_at));
    let (outcome, accounts) = observe(&mut tx, &rule, start, eligible_from, now).await?;
    let evaluation = record(&mut tx, &rule, start, mode, &outcome).await?;
    if flags && mode == "active" && !accounts.is_empty() {
        flag_accounts(&mut tx, &rule, start, evaluation, &accounts).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn record(
    tx: &mut Tx<'_>,
    rule: &Rule,
    start: OffsetDateTime,
    mode: &str,
    outcome: &Outcome,
) -> Result<Uuid, sqlx::Error> {
    let (status, count) = outcome.record();
    sqlx::query_scalar(
        "INSERT INTO admin_integrity_evaluations(rule_id,version,window_start,mode,status,hit_count)
         VALUES ($1,$2,$3,$4,$5,$6)
         ON CONFLICT (rule_id,version,window_start,mode) DO UPDATE
         SET evaluated_at=EXCLUDED.evaluated_at,
             status=CASE WHEN admin_integrity_evaluations.status='hit' OR EXCLUDED.status='no_data'
                        THEN admin_integrity_evaluations.status ELSE EXCLUDED.status END,
             hit_count=CASE WHEN EXCLUDED.mode='shadow'
                        THEN greatest(admin_integrity_evaluations.hit_count, EXCLUDED.hit_count)
                        WHEN admin_integrity_evaluations.status='hit'
                        THEN admin_integrity_evaluations.hit_count ELSE EXCLUDED.hit_count END
         RETURNING id")
        .bind(rule.rule_id).bind(rule.version).bind(start).bind(mode).bind(status).bind(count)
        .fetch_one(&mut **tx).await
}

/// One flag per (rule version, account, window); a replayed or repeated
/// evaluation of the same window keeps the first flag, cleared or not.
async fn flag_accounts(
    tx: &mut Tx<'_>,
    rule: &Rule,
    start: OffsetDateTime,
    evaluation: Uuid,
    accounts: &[Uuid],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO admin_integrity_account_flags(account_id,rule_id,version,window_start,evaluation_id)
         SELECT account, $2, $3, $4, $5 FROM unnest($1::uuid[]) account
         ON CONFLICT (rule_id,version,account_id,window_start) DO NOTHING",
    )
    .bind(accounts)
    .bind(rule.rule_id)
    .bind(rule.version)
    .bind(start)
    .bind(evaluation)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn observe(
    tx: &mut Tx<'_>,
    rule: &Rule,
    start: OffsetDateTime,
    eligible_from: OffsetDateTime,
    now: OffsetDateTime,
) -> Result<(Outcome, Vec<Uuid>), sqlx::Error> {
    let config = &rule.config.0;
    if !config.supported_scope() {
        return Ok((Outcome::NoData, Vec::new()));
    }
    let query_id = match config.kind {
        Kind::ItemSupply => "item_supply_by_type",
        Kind::MarketPrice => "market_price_series",
        Kind::Wealth => "top_wealth",
        Kind::LoginVolume => {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM security_events
                 WHERE kind='login_succeeded' AND created_at >= $1 AND created_at <= $2",
            )
            .bind(eligible_from)
            .bind(now)
            .fetch_one(&mut **tx)
            .await?;
            return Ok((
                Outcome::Observed(i32::from(count as f64 > config.threshold)),
                Vec::new(),
            ));
        }
        Kind::AccountLogins => {
            let rows: Vec<(Uuid, i64)> = sqlx::query_as(
                "SELECT account_id, count(*) OVER () FROM security_events
                 WHERE kind='login_succeeded' AND created_at >= $1 AND created_at <= $2
                 GROUP BY account_id HAVING count(*) > $3
                 ORDER BY EXISTS (SELECT 1 FROM admin_integrity_account_flags f
                                  WHERE f.rule_id=$5 AND f.version=$6 AND f.window_start=$7
                                    AND f.account_id=security_events.account_id),
                          count(*) DESC, account_id LIMIT $4",
            )
            .bind(eligible_from)
            .bind(now)
            .bind(config.threshold)
            .bind(FLAG_LIMIT)
            .bind(rule.rule_id)
            .bind(rule.version)
            .bind(start)
            .fetch_all(&mut **tx)
            .await?;
            let total = rows.first().map_or(0, |(_, total)| *total);
            return Ok((
                Outcome::Observed(i32::try_from(total).unwrap_or(i32::MAX)),
                rows.into_iter().map(|(account, _)| account).collect(),
            ));
        }
    };
    // Use the existing immutable receipt store behind the console's analytics reports.
    // A signed result must correspond to a console-admitted query and its world.
    let results: Vec<(Value, Value)> = sqlx::query_as(
        "SELECT r.params, a.payload->'result' FROM admin_control_requests r
         JOIN admin_control_results a ON a.request_id=r.request_id AND a.agent_id=r.agent_id
         WHERE r.operation='analytics.query' AND r.operation_version=1
          AND r.status='succeeded' AND a.status='succeeded'
          AND r.params->>'query_id'=$1 AND a.payload->'result'->>'query_id'=$1
          AND a.payload->'result'->'context'->>'world_id'=r.target->>'world_id'
          AND ($2='' OR r.target->>'world_id'=$2) AND r.created_at >= $3
          AND a.received_at <= $4 AND ($1='top_wealth' OR r.params->>'grain'='day')
          AND EXISTS (SELECT 1 FROM audit_log l WHERE l.request_id=r.request_id
                     AND l.actor=r.actor AND l.action='console.query.admitted')
         ORDER BY a.received_at DESC, a.result_id DESC LIMIT 256",
    )
    .bind(query_id)
    .bind(&config.world)
    .bind(start - Duration::days(i64::from(config.window_days) + 2))
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;
    let results: Vec<_> = results
        .into_iter()
        .filter_map(|(params, result)| {
            crate::control::result_schema::analytics_filters_match(&params, &result)
                .then_some(result)
        })
        .collect();
    Ok((analytics(config, &results, eligible_from, now), Vec::new()))
}

fn stamp(value: &Value) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value.as_str()?, &Rfc3339).ok()
}

type Series = BTreeMap<OffsetDateTime, Option<u64>>;

fn analytics(
    config: &Config,
    results: &[Value],
    eligible_from: OffsetDateTime,
    now: OffsetDateTime,
) -> Outcome {
    let mut series = BTreeMap::<(String, String, String, String, String), Series>::new();
    for result in results {
        if !matches!(
            result["completeness"].as_str(),
            Some("PROVEN_COMPLETE_FOR_DECLARED_DURABLE_SCOPE" | "NO_KNOWN_GAP_BEST_EFFORT")
        ) {
            continue;
        }
        let (Some(world), Some(rows), Some(watermark), Some(from), Some(to)) = (
            result["context"]["world_id"].as_str(),
            result["rows"].as_array(),
            stamp(&result["watermark"]),
            stamp(&result["filters"]["from"]),
            stamp(&result["filters"]["to"]),
        ) else {
            continue;
        };
        if (!config.world.is_empty() && world != config.world) || from >= to {
            continue;
        }
        let (subject, value) = match config.kind {
            Kind::ItemSupply => ("item_type_id", "quantity"),
            Kind::MarketPrice => ("item_type_id", "median_unit_price_gold"),
            Kind::Wealth => ("analytics_actor_id", "gold"),
            Kind::LoginVolume | Kind::AccountLogins => return Outcome::NoData,
        };
        for row in rows {
            let at = if config.kind == Kind::Wealth {
                Some(to)
            } else {
                stamp(&row["bucket_start"])
                    .filter(|at| *at >= from)
                    .map(|at| at + Duration::days(1))
                    .filter(|at| *at <= to)
            };
            let amount = row[value]
                .as_u64()
                .or_else(|| row[value].as_str()?.parse::<u64>().ok());
            let Some((at, amount)) = at.zip(amount) else {
                continue;
            };
            if at > watermark || at > now {
                continue;
            }
            let subject = match &row[subject] {
                Value::String(id) if !id.is_empty() => id.clone(),
                Value::Number(id) if id.is_u64() => id.to_string(),
                _ => continue,
            };
            let key = (
                world.to_owned(),
                subject,
                result["metric_revision"].to_string(),
                result["context"]["ruleset_revision"].to_string(),
                result["context"]["content_revision"].to_string(),
            );
            series
                .entry(key)
                .or_default()
                .entry(at)
                .and_modify(|value| {
                    if *value != Some(amount) {
                        *value = None;
                    }
                })
                .or_insert(Some(amount));
        }
    }
    let mut compared = false;
    let mut hits = std::collections::BTreeSet::new();
    for ((world, subject, ..), values) in series {
        for (&at, &amount) in values.range(eligible_from..) {
            let Some(amount) = amount else { continue };
            let score = match config.kind {
                Kind::ItemSupply => values
                    .get(&(at - Duration::days(1)))
                    .copied()
                    .flatten()
                    .filter(|previous| *previous > 0)
                    .map(|previous| {
                        (i128::from(amount) - i128::from(previous)) as f64 / previous as f64 * 100.0
                    }),
                Kind::Wealth => {
                    // Staff-generated ranking snapshots rarely land at the exact same second.
                    let previous_day = at - Duration::days(1);
                    let tolerance = Duration::hours(1);
                    values
                        .range((previous_day - tolerance)..=(previous_day + tolerance))
                        .filter_map(|(time, value)| value.map(|value| (time, value)))
                        .min_by_key(|(time, _)| (**time - previous_day).abs())
                        .map(|(time, previous)| {
                            (i128::from(amount) - i128::from(previous)) as f64 * 86400.0
                                / (at - *time).as_seconds_f64()
                        })
                }
                Kind::MarketPrice => deviation(&values, at, config.window_days, amount),
                Kind::LoginVolume | Kind::AccountLogins => None,
            };
            if let Some(score) = score {
                compared = true;
                if score > config.threshold {
                    hits.insert((world.clone(), subject.clone()));
                }
            }
        }
    }
    if compared {
        Outcome::Observed(i32::try_from(hits.len()).unwrap_or(i32::MAX))
    } else {
        Outcome::NoData
    }
}

fn deviation(values: &Series, at: OffsetDateTime, days: i32, current: u64) -> Option<f64> {
    let from = at - Duration::days(i64::from(days));
    let prior: Vec<_> = values
        .range(from..at)
        .filter_map(|(_, value)| {
            value.map(|value| (i128::from(value) - i128::from(current)) as f64)
        })
        .collect();
    if prior.len() < 2 {
        return None;
    }
    let mean = prior.iter().sum::<f64>() / prior.len() as f64;
    let sigma = (prior
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / prior.len() as f64)
        .sqrt();
    if sigma == 0.0 {
        return Some(if mean == 0.0 { 0.0 } else { f64::INFINITY });
    }
    Some(mean.abs() / sigma)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(kind: Kind, threshold: f64) -> Config {
        Config {
            kind,
            threshold,
            name: "Example".into(),
            window_days: 7,
            world: "world-a".into(),
            vocation: String::new(),
            min_level: String::new(),
            max_level: String::new(),
        }
    }

    fn supply(rows: Value) -> Value {
        json!({
            "completeness": "PROVEN_COMPLETE_FOR_DECLARED_DURABLE_SCOPE",
            "context": {"world_id": "world-a", "ruleset_revision": "1", "content_revision": "1"},
            "metric_revision": "1",
            "watermark": "2026-12-04T00:00:00Z",
            "filters": {"from":"2026-12-01T00:00:00Z", "to":"2026-12-04T00:00:00Z"},
            "rows": rows,
        })
    }

    #[test]
    fn adm2_integrity_flat_market_baseline_distinguishes_change_from_no_data() {
        let at = OffsetDateTime::UNIX_EPOCH;
        let baseline = Series::from([
            (at - Duration::days(2), Some(100)),
            (at - Duration::days(1), Some(100)),
        ]);
        assert_eq!(deviation(&baseline, at, 2, 100), Some(0.0));
        assert_eq!(deviation(&baseline, at, 2, 101), Some(f64::INFINITY));
        assert_eq!(deviation(&baseline, at, 2, 99), Some(f64::INFINITY));
        assert_eq!(deviation(&baseline, at, 1, 100), None);
    }

    #[test]
    fn adm2_integrity_threshold_hit_counts_distinct_subjects() -> Result<(), &'static str> {
        let result = supply(json!([
            {"bucket_start":"2026-12-01T00:00:00Z","item_type_id":42,"quantity":"100"},
            {"bucket_start":"2026-12-02T00:00:00Z","item_type_id":42,"quantity":"125"},
            {"bucket_start":"2026-12-03T00:00:00Z","item_type_id":42,"quantity":"200"}
        ]));
        let now = stamp(&result["watermark"]).ok_or("invalid supply fixture watermark")?;
        let start = now - Duration::days(1);
        let results = [result.clone(), result];
        assert_eq!(
            analytics(&config(Kind::ItemSupply, 20.0), &results, start, now),
            Outcome::Observed(1)
        );
        assert_eq!(
            analytics(&config(Kind::ItemSupply, 100.0), &results, start, now),
            Outcome::Observed(0)
        );
        assert_eq!(
            analytics(
                &config(Kind::ItemSupply, 20.0),
                &results,
                now + Duration::seconds(1),
                now
            ),
            Outcome::NoData
        );
        Ok(())
    }

    #[test]
    fn adm2_integrity_missing_incomplete_and_conflicting_data_never_hits()
    -> Result<(), &'static str> {
        let result = supply(json!([
            {"bucket_start":"2026-12-02T00:00:00Z","item_type_id":42,"quantity":"100"},
            {"bucket_start":"2026-12-03T00:00:00Z","item_type_id":42,"quantity":"200"}
        ]));
        let now = stamp(&result["watermark"]).ok_or("invalid supply fixture watermark")?;
        let rule = config(Kind::ItemSupply, 20.0);
        let mut conflicting = result.clone();
        conflicting["rows"][1]["quantity"] = json!("150");
        let mut incomplete = result.clone();
        incomplete["completeness"] = json!("PARTIAL");
        let mut uncovered = result.clone();
        uncovered["filters"]["from"] = json!("2026-12-02T12:00:00Z");
        for reports in [
            vec![],
            vec![incomplete],
            vec![uncovered],
            vec![result, conflicting],
        ] {
            assert_eq!(analytics(&rule, &reports, now, now), Outcome::NoData);
        }
        assert_eq!(Outcome::NoData.record(), ("no_data", 0));
        Ok(())
    }

    #[test]
    fn adm2_integrity_market_and_wealth_use_daily_comparisons() -> Result<(), &'static str> {
        let market = supply(json!([
            {"bucket_start":"2026-12-01T00:00:00Z","item_type_id":42,"median_unit_price_gold":"100"},
            {"bucket_start":"2026-12-02T00:00:00Z","item_type_id":42,"median_unit_price_gold":"120"},
            {"bucket_start":"2026-12-03T00:00:00Z","item_type_id":42,"median_unit_price_gold":"144"}
        ]));
        let now = stamp(&market["watermark"]).ok_or("invalid market fixture watermark")?;
        assert_eq!(
            analytics(&config(Kind::MarketPrice, 3.0), &[market], now, now),
            Outcome::Observed(1)
        );
        let previous =
            supply(json!([{"analytics_actor_id":"pseudonym-42","gold":"90071992547409920"}]));
        let mut latest = previous.clone();
        let mut previous = previous;
        previous["filters"]["to"] = json!("2026-12-03T00:00:00Z");
        latest["rows"][0]["gold"] = json!("90071992547409922");
        assert_eq!(
            analytics(&config(Kind::Wealth, 1.0), &[previous, latest], now, now),
            Outcome::Observed(1)
        );
        Ok(())
    }
}
