//! Node resources and samples from the signed Game channel.
use super::{monitoring::Phase2Result, *};
use crate::control::{self, commands as intents};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const PATH: &str = "/console/monitoring/nodes";
const SERIES: &str = "ops.metrics.series";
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
    node: Option<String>,
    request: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeriesForm {
    _csrf: String,
    lang: String,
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
    node: Option<String>,
    topology: Option<String>,
    drain: Option<String>,
    csrf: Option<String>,
    poll: Option<String>,
    state: &'static str,
    metric: Option<String>,
    points: Vec<Point>,
    fields: Vec<(String, String)>,
    updated: Option<String>,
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
                at: at.format(&Rfc3339).ok()?,
                value: point.get("value")?.as_number().map(ToString::to_string),
            })
        })
        .collect()
}

async fn authorize<P: Permissions>(permissions: &P, actor: CheckContext) -> Result<(), Error> {
    permissions.check(actor, Operation::Node).await?;
    permissions
        .check_report(actor, Permission::GameOpsRead)
        .await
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

fn selection_url(lang: &str, node: &str, request: Option<Uuid>) -> Result<String, Error> {
    let mut params = vec![("lang", lang.to_owned()), ("node", node.to_owned())];
    if let Some(request) = request {
        params.push(("request", request.to_string()));
    }
    let query = serde_urlencoded::to_string(params).map_err(|_| Error::Invalid)?;
    Ok(format!("{PATH}?{query}"))
}

fn topology_url(lang: &str, node: &str, agent: &str) -> Option<String> {
    let query = serde_urlencoded::to_string([("node", node), ("agent", agent)]).ok()?;
    Some(format!("/{lang}/admin/console/worlds?{query}"))
}

fn node_target(node: &str) -> control::Target {
    control::Target {
        node_id: Some(node.to_owned()),
        ..Default::default()
    }
}

async fn drain_link<P: Permissions>(
    permissions: &P,
    actor: CheckContext,
    op: &control::catalog::GameOperation,
    node: &str,
    selected: &control::Agent,
    agents: &[control::Agent],
    lang: &str,
) -> Option<String> {
    let owner = intents::drain_owner(agents, node)?;
    if op.name != DRAIN
        || owner.agent_id != selected.agent_id
        || owner.owner_epoch != selected.owner_epoch
    {
        return None;
    }
    for permission in intents::permissions(op).ok()? {
        permissions.check_report(actor, permission).await.ok()?;
    }
    topology_url(lang, node, &owner.agent_id)
}

fn resources(
    lang: &str,
    record: Option<&Record>,
    topology_at: Option<OffsetDateTime>,
    last_verified: Option<OffsetDateTime>,
    series: Option<(&str, &[Point], OffsetDateTime)>,
) -> (Vec<(String, String)>, Option<String>) {
    let updated = topology_at
        .into_iter()
        .chain(series.map(|(_, _, at)| at))
        .chain(last_verified)
        .max()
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
        let value = if let Some((_, points, _)) = series.filter(|(name, _, _)| *name == metric) {
            points
                .iter()
                .max_by_key(|point| OffsetDateTime::parse(&point.at, &Rfc3339).ok())
                .and_then(|point| point.value.clone())
        } else {
            topology_value(label)
                .filter(|value| {
                    label != "cpu"
                        || value.parse::<f64>().ok() != Some(0.0)
                        || (topology_value("memory").is_some() && topology_value("build").is_some())
                })
                .map(str::to_owned)
        };
        (
            text(lang, &format!("report-value-{}", metric.replace('_', "-"))),
            value.unwrap_or_else(|| text(lang, "unavailable")),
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
        || selection
            .node
            .as_deref()
            .is_some_and(|node| !valid_node(node))
    {
        return Err(Error::Invalid);
    }

    let agents = console.channel.store.agents().await.unwrap_or_default();
    let node_ids: std::collections::BTreeSet<_> = agents
        .iter()
        .flat_map(|agent| agent.served_nodes.iter())
        .collect();
    let nodes = node_ids
        .into_iter()
        .map(|node| {
            Ok(panels::Link {
                label: node.clone(),
                url: selection_url(lang, node, None)?,
            })
        })
        .collect::<Result<_, Error>>()?;
    let mut page = NodePage {
        lang,
        nav: navigation(&console.permissions, actor, lang).await,
        nodes,
        node: selection.node,
        topology: None,
        drain: None,
        csrf: None,
        poll: None,
        state: "unavailable",
        metric: None,
        points: vec![],
        fields: vec![],
        updated: None,
    };
    if let Some(node) = page.node.as_deref() {
        let live = console
            .channel
            .store
            .current_channel_agents(&console.pool)
            .await
            .unwrap_or_default();
        let selected = live
            .iter()
            .find(|agent| agent.served_nodes.iter().any(|id| id == node))
            .filter(|agent| console.channel.has_result_authority(agent));
        let mut topology = None;
        if let Some(agent) = selected {
            page.topology = topology_url(lang, node, &agent.agent_id);
            let commands = console.channel.commands(console.enabled);
            if commands.signer.is_some()
                && let Ok(op) = commands.operation(DRAIN)
            {
                page.drain =
                    drain_link(&console.permissions, actor, op, node, agent, &agents, lang).await;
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
                .read(
                    actor.account,
                    &agent.agent_id,
                    Operation::Node,
                    Some(node),
                    None,
                )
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
                    node,
                    result.observed_at.into(),
                )
                .await?;
                topology = Some(result);
            }
        }

        let series_at = if let Some(id) = selection.request
            && console
                .channel
                .store
                .get(id)
                .await
                .ok()
                .flatten()
                .is_some_and(|request| {
                    request.actor == actor.account
                        && request.operation == SERIES
                        && request.target.0 == node_target(node)
                }) {
            page.poll = Some(selection_url(lang, node, Some(id))?);
            let receipt = console
                .channel
                .phase2_result(actor.account, SERIES, id)
                .await;
            if matches!(receipt, Ok(Phase2Result::Pending)) {
                page.state = "pending";
            }
            if let Ok(Phase2Result::Succeeded {
                target,
                params,
                value,
                completed,
            }) = receipt
                && let Some((metric, points)) = scoped_series(node, &target, &params, &value)
            {
                record_observation(&console.pool, actor, id, node, completed).await?;
                if points.iter().any(|point| point.value.is_some()) {
                    page.state =
                        if OffsetDateTime::now_utc() - completed < time::Duration::minutes(1) {
                            "fresh"
                        } else {
                            "stale"
                        };
                }
                page.metric = Some(metric.to_owned());
                page.points = points;
                Some(completed)
            } else {
                None
            }
        } else {
            None
        };
        let last_verified = last_verified(&console.pool, actor, node).await;

        (page.fields, page.updated) = resources(
            lang,
            topology.as_ref().and_then(|result| result.records.first()),
            topology.as_ref().map(|result| result.observed_at.into()),
            last_verified,
            series_at
                .zip(page.metric.as_deref())
                .map(|(at, metric)| (metric, page.points.as_slice(), at)),
        );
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
    node: &str,
    verified_at: OffsetDateTime,
) -> Result<(), Error> {
    record_console_view(
        pool,
        actor,
        request,
        OBSERVATION,
        json!({"node": node, "verified_at": verified_at.unix_timestamp()}),
    )
    .await
    .map_err(|_| Error::Unavailable)
}

async fn last_verified(pool: &PgPool, actor: CheckContext, node: &str) -> Option<OffsetDateTime> {
    let stamp: Option<i64> = sqlx::query_scalar(
        "SELECT max((after->>'verified_at')::bigint) FROM audit_log
         WHERE actor=$1 AND action='console.viewed' AND target=$2 AND after->>'node'=$3",
    )
    .bind(actor.account)
    .bind(OBSERVATION)
    .bind(node)
    .fetch_one(pool)
    .await
    .ok()?;
    stamp.and_then(|stamp| OffsetDateTime::from_unix_timestamp(stamp).ok())
}

fn scoped_series<'a>(
    node: &str,
    target: &control::Target,
    params: &'a Value,
    value: &Value,
) -> Option<(&'a str, Vec<Point>)> {
    if *target != node_target(node) {
        return None;
    }
    let metric = params["metric"].as_str()?;
    Some((metric, series_points(metric, value)?))
}

fn valid_node(node: &str) -> bool {
    !node.trim().is_empty() && node.len() <= 256 && !node.chars().any(char::is_control)
}

async fn submit<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    Form(form): Form<SeriesForm>,
) -> Result<Redirect, Error> {
    authorize(&console.permissions, actor).await?;
    if !valid_node(&form.node)
        || !METRICS.contains(&form.metric.as_str())
        || !matches!(form.lang.as_str(), "en" | "pl")
    {
        return Err(Error::Invalid);
    }
    let to = OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .map_err(|_| Error::Unavailable)?;
    let from = (to - time::Duration::hours(1))
        .format(&Rfc3339)
        .map_err(|_| Error::Unavailable)?;
    let to = to.format(&Rfc3339).map_err(|_| Error::Unavailable)?;
    let request = console
        .channel
        .submit_phase2(
            actor,
            &session,
            SERIES,
            node_target(&form.node),
            json!({"metric": form.metric, "from": from, "to": to, "step_seconds": 60}),
        )
        .await?;
    Ok(Redirect::to(&selection_url(
        &form.lang,
        &form.node,
        Some(request),
    )?))
}

#[cfg(test)]
#[path = "node_telemetry_tests.rs"]
mod tests;
