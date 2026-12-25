//! Node resources and samples from the signed Game channel.
use super::{
    monitoring::{Phase2Result, receipt_fresh},
    *,
};
use crate::control::{self, commands as intents};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const PATH: &str = "/console/monitoring/nodes";
pub(super) const SERIES: &str = "ops.metrics.series";
const DRAIN: &str = "node.drain";
const METRICS: &[&str] = &[
    "tick_time_ms",
    "players_online",
    "cpu_percent",
    "memory_bytes",
    "disk_used_bytes",
    "pg_pool_wait_ms",
    "queue_depth",
    "error_rate_per_second",
];

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct NodeSelection {
    lang: Option<String>,
    world: Option<String>,
    node: Option<String>,
    request: Option<Uuid>,
    #[serde(default)]
    unavailable: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeriesForm {
    _csrf: String,
    lang: String,
    world: Option<String>,
    node: String,
    metric: String,
}

#[derive(Template)]
#[template(
    path = "admin/node_telemetry.html",
    config = "src/console/templates/askama.toml"
)]
struct NodePage {
    lang: &'static str,
    nav: Vec<panels::Link>,
    nodes: Vec<panels::Link>,
    world: Option<String>,
    node: Option<String>,
    topology: Option<String>,
    drain: Option<String>,
    csrf: Option<String>,
    poll: Option<String>,
    state: &'static str,
    metric: Option<String>,
    points: Vec<Point>,
    fields: Vec<ResourceField>,
    updated: Option<String>,
    series_updated: Option<String>,
}

impl NodePage {
    fn tr(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn metric_label(&self, metric: &str) -> String {
        self.tr(&format!("report-value-{}", metric.replace('_', "-")))
    }

    fn metrics(&self) -> &'static [&'static str] {
        METRICS
    }

    fn apply_series(
        &mut self,
        metric: &str,
        points: Vec<Point>,
        completed: OffsetDateTime,
        now: OffsetDateTime,
    ) {
        self.state = series_state(&points, completed, now);
        self.series_updated = completed
            .to_offset(time::UtcOffset::UTC)
            .format(&Rfc3339)
            .ok();
        if receipt_fresh(completed, now) {
            self.metric = Some(metric.to_owned());
            self.points = points;
        }
    }
}

struct Point {
    at: String,
    value: Option<String>,
}

fn series_points(metric: &str, result: &Value) -> Option<Vec<Point>> {
    if !METRICS.contains(&metric)
        || result["metric"].as_str() != Some(metric)
        || !control::result_schema::valid_success(SERIES, 1, result)
    {
        return None;
    }
    result["points"]
        .as_array()?
        .iter()
        .map(|point| {
            let at = OffsetDateTime::parse(point["at"].as_str()?, &Rfc3339).ok()?;
            Some(Point {
                at: at.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok()?,
                value: point["value"].as_number().map(ToString::to_string),
            })
        })
        .collect()
}

pub(super) const GRANTS: [Permission; 2] = [Permission::GameNodeRead, Permission::GameOpsRead];

async fn authorize<P: Permissions>(permissions: &P, actor: CheckContext) -> Result<(), Error> {
    permissions.check(actor, Operation::Node).await?;
    permissions.check_report(actor, GRANTS[1]).await
}

pub(super) async fn link<P: Permissions>(
    permissions: &P,
    actor: CheckContext,
    lang: &str,
) -> Option<panels::Link> {
    authorize(permissions, actor).await.ok()?;
    Some(panels::Link {
        url: format!("{PATH}?lang={lang}"),
        label: text(lang, "adm3-a-title"),
    })
}

/// The telemetry page of one node, for staff who may open it.
pub(super) async fn node_link<P: Permissions>(
    permissions: &P,
    actor: CheckContext,
    lang: &str,
    world: Option<&str>,
    node: &str,
) -> Option<String> {
    authorize(permissions, actor).await.ok()?;
    selection_url(lang, NodeRef { world, node }, None).ok()
}

pub(super) fn routes<P: Permissions>(console: Console<P, StoredChannel>) -> Router {
    if !console.enabled {
        return Router::new();
    }
    Router::new()
        .route(
            "/console/monitoring/nodes",
            get(page::<P>).post(submit::<P>),
        )
        .with_state(Arc::new(console))
}

/// A node and, when it is known, the World it was opened from.
#[derive(Clone, Copy)]
struct NodeRef<'a> {
    world: Option<&'a str>,
    node: &'a str,
}

impl NodeRef<'_> {
    // Dispatch can supply a World for a node-only selection.
    fn admitted(self, target: &control::Target) -> Option<NodeRef<'_>> {
        let at = NodeRef {
            world: target.world_id.as_deref(),
            node: target.node_id.as_deref()?,
        };
        (self.node == at.node
            && self.world.is_none_or(|world| Some(world) == at.world)
            && target.character_id.is_none()
            && target.account_ref.is_none())
        .then_some(at)
    }

    fn target(self) -> control::Target {
        control::Target {
            world_id: self.world.map(str::to_owned),
            node_id: Some(self.node.to_owned()),
            ..Default::default()
        }
    }
}

async fn series_target(
    channel: &StoredChannel,
    actor: CheckContext,
    id: Uuid,
) -> Option<control::Target> {
    let request = channel.store.get(id).await.ok()??;
    (request.actor == actor.account && request.operation == SERIES).then_some(request.target.0)
}

fn selection_url(lang: &str, at: NodeRef<'_>, request: Option<Uuid>) -> Result<String, Error> {
    let mut params = vec![("lang", lang.to_owned())];
    if let Some(world) = at.world {
        params.push(("world", world.to_owned()));
    }
    params.push(("node", at.node.to_owned()));
    if let Some(request) = request {
        params.push(("request", request.to_string()));
    }
    let query = serde_urlencoded::to_string(params).map_err(|_| Error::Invalid)?;
    Ok(format!("{PATH}?{query}"))
}

fn topology_url(lang: &str, at: NodeRef<'_>, agent: &str) -> Option<String> {
    let mut params = vec![("node", at.node), ("agent", agent)];
    params.extend(at.world.map(|world| ("world", world)));
    let query = serde_urlencoded::to_string(params).ok()?;
    Some(format!("/{lang}/admin/console/worlds?{query}"))
}

async fn drain_link<P: Permissions>(
    permissions: &P,
    actor: CheckContext,
    op: &control::catalog::GameOperation,
    at: NodeRef<'_>,
    selected: &control::Agent,
    agents: &[control::Agent],
    lang: &str,
) -> Option<String> {
    let owner = intents::drain_owner(agents, &at.target())?;
    if op.name != DRAIN
        || owner.agent_id != selected.agent_id
        || owner.owner_epoch != selected.owner_epoch
    {
        return None;
    }
    for permission in intents::permissions(op).ok()? {
        permissions.check_report(actor, permission).await.ok()?;
    }
    topology_url(lang, at, &owner.agent_id)
}

fn point_time(point: &Point) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(&point.at, &Rfc3339).ok()
}

fn current_sample(points: &[Point], now: OffsetDateTime) -> Option<(&str, OffsetDateTime)> {
    let (point, at) = points
        .iter()
        .filter_map(|point| Some((point, point_time(point)?)))
        .max_by_key(|(_, at)| *at)?;
    receipt_fresh(at, now).then_some((point.value.as_deref()?, at))
}

fn series_state(points: &[Point], completed: OffsetDateTime, now: OffsetDateTime) -> &'static str {
    if !receipt_fresh(completed, now) {
        "stale"
    } else if points.iter().any(|point| {
        point.value.is_some() && point_time(point).is_some_and(|at| receipt_fresh(at, now))
    }) {
        "fresh"
    } else if points.iter().any(|point| point.value.is_some()) {
        "stale"
    } else {
        "unavailable"
    }
}

type ResourceField = (String, String, Option<String>);

fn resources(
    lang: &str,
    record: Option<&Record>,
    topology_at: Option<OffsetDateTime>,
    last_verified: Option<OffsetDateTime>,
    series: Option<(&str, &[Point], OffsetDateTime)>,
    now: OffsetDateTime,
) -> (Vec<ResourceField>, Option<String>) {
    let updated = last_verified
        .max(topology_at)
        .max(series.map(|(_, _, at)| at))
        .and_then(|at| at.format(&Rfc3339).ok());
    let topology_value = |key| {
        record?
            .fields
            .iter()
            .find(|field| field.label.key() == key)
            .and_then(|field| match &field.value {
                FieldValue::Text(value) if !value.is_empty() => Some(value.as_str()),
                _ => None,
            })
    };
    let fields = [
        ("cpu_percent", "cpu"),
        ("memory_bytes", "memory"),
        ("disk_used_bytes", "disk"),
    ]
    .into_iter()
    .map(|(metric, label)| {
        let sample = if let Some((_, points, completed)) =
            series.filter(|(name, _, _)| *name == metric)
        {
            receipt_fresh(completed, now)
                .then(|| current_sample(points, now))
                .flatten()
        } else {
            topology_at
                .filter(|at| receipt_fresh(*at, now))
                .zip(topology_value(label).filter(|value| {
                    label != "cpu"
                        || value.parse::<f64>().ok() != Some(0.0)
                        || (topology_value("memory").is_some() && topology_value("build").is_some())
                }))
                .map(|(at, value)| (value, at))
        };
        (
            text(lang, &format!("report-value-{}", metric.replace('_', "-"))),
            sample.map_or_else(|| text(lang, "unavailable"), |(value, _)| value.to_owned()),
            sample.and_then(|(_, at)| at.format(&Rfc3339).ok()),
        )
    })
    .collect();
    (fields, updated)
}

async fn page<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    session: Option<Extension<BrowserSession>>,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    Query(selection): Query<NodeSelection>,
) -> Result<Response, Error> {
    authorize(&console.permissions, actor).await?;
    let lang = super::lang(
        &headers,
        chrome.as_deref(),
        &Selection {
            lang: selection.lang,
            ..Default::default()
        },
    );
    if selection
        .request
        .is_some_and(|id| id.get_version_num() != 7)
        || [&selection.world, &selection.node]
            .into_iter()
            .flatten()
            .any(|id| !valid_id(id))
    {
        return Err(Error::Invalid);
    }

    let agents = console.channel.store.agents().await.unwrap_or_default();
    let node_ids: std::collections::BTreeSet<_> = agents
        .iter()
        .flat_map(|agent| agent.served_nodes.iter())
        .collect();
    record_console_inventory(
        &console.pool,
        actor,
        "adm3-a-node-inventory",
        node_ids.len(),
    )
    .await?;
    let nodes = node_ids
        .into_iter()
        .map(|node| {
            Ok(panels::Link {
                label: node.clone(),
                url: selection_url(lang, NodeRef { world: None, node }, None)?,
            })
        })
        .collect::<Result<_, Error>>()?;
    let mut page = NodePage {
        lang,
        nav: navigation(&console.permissions, actor, lang).await,
        nodes,
        world: selection.world.clone(),
        node: selection.node.clone(),
        topology: None,
        drain: None,
        csrf: None,
        poll: None,
        state: "unavailable",
        metric: None,
        points: vec![],
        fields: vec![],
        updated: None,
        series_updated: None,
    };
    if let Some(node) = selection.node.as_deref() {
        let at = NodeRef {
            world: selection.world.as_deref(),
            node,
        };
        let admitted = match selection.request {
            Some(id) => series_target(&console.channel, actor, id).await,
            None => None,
        };
        let scope = admitted.as_ref().and_then(|target| at.admitted(target));
        let series_request = selection.request.filter(|_| scope.is_some());
        let at = scope.unwrap_or(at);
        page.world = at.world.map(str::to_owned);
        let target = at.target();
        let live = console
            .channel
            .store
            .current_channel_agents(&console.pool)
            .await
            .unwrap_or_default();
        let selected = live
            .iter()
            .find(|agent| agent.serves(&target))
            .filter(|agent| console.channel.has_result_authority(agent));
        let mut topology = None;
        if let Some(agent) = selected {
            page.topology = topology_url(lang, at, &agent.agent_id);
            let commands = console.channel.commands(console.enabled);
            if commands.signer.is_some()
                && let Ok(op) = commands.operation(DRAIN)
            {
                page.drain =
                    drain_link(&console.permissions, actor, op, at, agent, &agents, lang).await;
            }
            if console.channel.phase2_enabled(SERIES)
                && commands.signer.is_some()
                && agent.advertised_operations.iter().any(|op| {
                    op.operation == SERIES
                        && op.operation_version == 1
                        && op.kind == control::Kind::Query
                })
                && let Some(Extension(session)) = session
            {
                page.csrf = Some(session.csrf_token().await.map_err(|_| Error::Unavailable)?);
            }
            if let Ok(view) = console
                .channel
                .read_node(actor.account, &agent.agent_id, &target)
                .await
                && connected(&view, Operation::Node, SystemTime::now())
                && let Some(result) = view.result
                && result.owner_epoch == agent.owner_epoch as u64
                && result
                    .records
                    .iter()
                    .any(|record| matches!(&record.name, RecordName::Text(id) if id == node))
            {
                record_observation(
                    &console.pool,
                    actor,
                    result.request_id,
                    at,
                    result.observed_at.into(),
                )
                .await?;
                topology = Some(result);
            }
        }

        let now = OffsetDateTime::now_utc();
        let mut series_metric = None;
        let series_at = if !selection.unavailable
            && let Some(id) = series_request
        {
            page.poll = Some(selection_url(lang, at, Some(id))?);
            let receipt = console
                .channel
                .phase2_result(actor.account, SERIES, id)
                .await;
            if matches!(receipt, Ok(Phase2Result::Pending)) {
                page.state = "pending";
            }
            if let Ok(Phase2Result::Succeeded {
                target: answered,
                params,
                value,
                completed,
                ..
            }) = receipt
                && let Some((metric, points)) = scoped_series(at, &answered, &params, &value)
            {
                record_observation(&console.pool, actor, id, at, completed).await?;
                page.apply_series(metric, points, completed, OffsetDateTime::now_utc());
                series_metric = Some(metric.to_owned());
                Some(completed)
            } else {
                None
            }
        } else {
            None
        };
        let last_observation = last_verified(&console.pool, actor, at, None).await;

        (page.fields, page.updated) = resources(
            lang,
            topology.as_ref().and_then(|result| {
                result
                    .records
                    .iter()
                    .find(|record| matches!(&record.name, RecordName::Text(id) if id == node))
            }),
            topology.as_ref().map(|result| result.observed_at.into()),
            last_observation,
            series_at
                .zip(series_metric.as_deref())
                .map(|(at, metric)| (metric, page.points.as_slice(), at)),
            now,
        );
        if page.series_updated.is_none()
            && let Some(id) = series_request
        {
            page.series_updated = last_verified(&console.pool, actor, at, Some(id))
                .await
                .and_then(|at| at.format(&Rfc3339).ok());
        }
    }
    Ok(oteryn_web::render(&page))
}

// Retain only the timestamp of a previously verified observation. Current owner
// and receipt checks still gate all values and actions.
const OBSERVATION: &str = "adm3-a-node-observation";

async fn record_observation(
    pool: &PgPool,
    actor: CheckContext,
    request: Uuid,
    at: NodeRef<'_>,
    verified_at: OffsetDateTime,
) -> Result<(), Error> {
    record_console_view(
        pool,
        actor,
        request,
        OBSERVATION,
        json!({"node": at.node, "world": at.world, "verified_at": verified_at.unix_timestamp()}),
    )
    .await
    .map_err(|_| Error::Unavailable)
}

async fn last_verified(
    pool: &PgPool,
    actor: CheckContext,
    at: NodeRef<'_>,
    request: Option<Uuid>,
) -> Option<OffsetDateTime> {
    let stamp: Option<i64> = sqlx::query_scalar(
        "SELECT max((after->>'verified_at')::bigint) FROM audit_log
         WHERE actor=$1 AND action='console.viewed' AND target=$2 AND after->>'node'=$3
           AND (after->>'world') IS NOT DISTINCT FROM $5::text
           AND ($4::uuid IS NULL OR request_id=$4)",
    )
    .bind(actor.account)
    .bind(OBSERVATION)
    .bind(at.node)
    .bind(request)
    .bind(at.world)
    .fetch_one(pool)
    .await
    .ok()?;
    stamp.and_then(|stamp| OffsetDateTime::from_unix_timestamp(stamp).ok())
}

fn scoped_series<'a>(
    at: NodeRef<'_>,
    target: &control::Target,
    params: &'a Value,
    value: &Value,
) -> Option<(&'a str, Vec<Point>)> {
    if *target != at.target() {
        return None;
    }
    let metric = params["metric"].as_str()?;
    Some((metric, series_points(metric, value)?))
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
}

async fn submit<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    Form(form): Form<SeriesForm>,
) -> Result<Redirect, Error> {
    authorize(&console.permissions, actor).await?;
    if !valid_id(&form.node)
        || form.world.as_deref().is_some_and(|world| !valid_id(world))
        || !METRICS.contains(&form.metric.as_str())
        || !matches!(form.lang.as_str(), "en" | "pl")
    {
        return Err(Error::Invalid);
    }
    let at = NodeRef {
        world: form.world.as_deref(),
        node: &form.node,
    };
    let to = OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .map_err(|_| Error::Unavailable)?;
    let from = (to - time::Duration::hours(1))
        .format(&Rfc3339)
        .map_err(|_| Error::Unavailable)?;
    let to = to.format(&Rfc3339).map_err(|_| Error::Unavailable)?;
    let result = console
        .channel
        .submit_phase2_with_grants(
            actor,
            &session,
            SERIES,
            at.target(),
            json!({"metric": form.metric, "from": from, "to": to, "step_seconds": 60}),
            &GRANTS,
        )
        .await;
    let url = match result {
        Ok(request) => {
            let target = series_target(&console.channel, actor, request)
                .await
                .ok_or(Error::Unavailable)?;
            let admitted = at.admitted(&target).ok_or(Error::Unavailable)?;
            selection_url(&form.lang, admitted, Some(request))?
        }
        Err(Error::Unavailable) => {
            format!("{}&unavailable=true", selection_url(&form.lang, at, None)?)
        }
        Err(error) => return Err(error),
    };
    Ok(Redirect::to(&url))
}

#[cfg(test)]
#[path = "node_telemetry_tests.rs"]
mod tests;
