//! Staff pages for signed phase-2 reads.
use super::{analytics::Analytics, *};
use crate::control::{self, catalog};
use axum::extract::Path;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) const RECEIPT_FRESHNESS: time::Duration = time::Duration::minutes(1);

pub(super) fn receipt_fresh(completed: OffsetDateTime, now: OffsetDateTime) -> bool {
    completed <= now && now - completed < RECEIPT_FRESHNESS
}

pub(super) fn receipt_remaining_ms(completed: OffsetDateTime, now: OffsetDateTime) -> Option<i64> {
    if !receipt_fresh(completed, now) {
        return None;
    }
    let remaining = (completed + RECEIPT_FRESHNESS - now).whole_milliseconds();
    i64::try_from(remaining.max(1)).ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Report {
    Analytics(Analytics),
    Metrics,
    Alerts,
    Logs,
}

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
const LEVELS: &[&str] = &["error", "warn", "info", "debug"];

impl Report {
    fn all() -> impl Iterator<Item = Self> {
        Analytics::ALL.into_iter().map(Self::Analytics).chain([
            Self::Metrics,
            Self::Alerts,
            Self::Logs,
        ])
    }

    fn id(self) -> &'static str {
        match self {
            Self::Analytics(form) => form.id(),
            Self::Metrics => "metrics",
            Self::Alerts => "alerts",
            Self::Logs => "logs",
        }
    }

    fn path(self) -> String {
        format!("/console/reports/{}", self.id())
    }

    fn title(self, lang: &str) -> String {
        text(lang, &format!("report-{}", self.id().replace('_', "-")))
    }

    fn operation(self) -> &'static str {
        match self {
            Self::Analytics(_) => "analytics.query",
            Self::Metrics => "ops.metrics.series",
            Self::Alerts => "ops.alerts.list",
            Self::Logs => "ops.logs.tail",
        }
    }

    fn permission(self) -> Result<Permission, Error> {
        catalog::GAME_OPERATIONS
            .iter()
            .find(|op| op.name == self.operation())
            .and_then(|op| op.permission.parse().ok())
            .ok_or(Error::Denied)
    }

    fn filters(self) -> &'static [&'static str] {
        match self {
            Self::Analytics(form) => form.filters(),
            Self::Metrics => &["metric"],
            Self::Alerts => &["limit"],
            Self::Logs => &["level", "channel_id", "limit"],
        }
    }

    fn params(self, form: &QueryForm, now: OffsetDateTime) -> Result<Value, Error> {
        if self == Self::Alerts {
            return Ok(json!({"limit": form.limit.unwrap_or(25)}));
        }
        let (hours, grain, step) = match form.range.as_deref() {
            Some("1h") => (1, "minute", 60),
            Some("24h") => (24, "hour", 3600),
            Some("7d") if matches!(self, Self::Analytics(_)) => (168, "day", 3600),
            _ => return Err(Error::Invalid),
        };
        let to = now.replace_nanosecond(0).map_err(|_| Error::Invalid)?;
        let from = (to - time::Duration::hours(hours))
            .format(&Rfc3339)
            .map_err(|_| Error::Invalid)?;
        let to = to.format(&Rfc3339).map_err(|_| Error::Invalid)?;
        match self {
            Self::Analytics(query) => query.params(form, &from, &to, grain),
            Self::Metrics => Ok(json!({
                "metric": form.metric.as_deref().ok_or(Error::Invalid)?,
                "from": from, "to": to, "step_seconds": step,
            })),
            Self::Logs => Ok(json!({
                "limit": form.limit.unwrap_or(100), "from": from, "to": to,
                "level": optional_text(form.level.as_deref())?,
                "channel_id": optional_text(form.channel_id.as_deref())?,
            })),
            Self::Alerts => Err(Error::Invalid),
        }
    }

    fn accepts_target(self, node: bool) -> bool {
        match self {
            Self::Analytics(_) => !node,
            Self::Metrics | Self::Logs => node,
            Self::Alerts => true,
        }
    }

    fn matches_params(self, params: &Value) -> bool {
        match self {
            Self::Analytics(query) => params["query_id"].as_str() == Some(query.id()),
            _ => true,
        }
    }

    fn table(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::Analytics(query) => ("rows", query.columns()),
            Self::Metrics => ("points", &["at", "value"]),
            Self::Alerts => (
                "alerts",
                &[
                    "alert_id",
                    "kind",
                    "opened_at",
                    "acknowledged_at",
                    "world_id",
                    "node_id",
                ],
            ),
            Self::Logs => (
                "lines",
                &[
                    "ts", "level", "process", "module", "event", "code", "world", "channel",
                    "build", "wire",
                ],
            ),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct QueryForm {
    _csrf: String,
    target: String,
    continuation: Option<Uuid>,
    lang: Option<String>,
    range: Option<String>,
    item_type_id: Option<String>,
    npc_type_id: Option<String>,
    source: Option<String>,
    metric: Option<String>,
    level: Option<String>,
    channel_id: Option<String>,
    pub(super) limit: Option<u16>,
}

fn optional_text(value: Option<&str>) -> Result<Value, Error> {
    match value.filter(|value| !value.is_empty()) {
        None => Ok(Value::Null),
        Some(value) if value.len() <= 128 && !value.chars().any(char::is_control) => {
            Ok(json!(value))
        }
        Some(_) => Err(Error::Invalid),
    }
}

impl QueryForm {
    pub(super) fn source_value(&self) -> Result<Value, Error> {
        optional_text(self.source.as_deref())
    }

    pub(super) fn npc_type(&self) -> Result<Value, Error> {
        optional_text(self.npc_type_id.as_deref())
    }

    pub(super) fn item_type(&self, required: bool) -> Result<Value, Error> {
        match self
            .item_type_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            Some(value) => value
                .parse::<u32>()
                .map(|id| json!(id))
                .map_err(|_| Error::Invalid),
            None if required => Err(Error::Invalid),
            None => Ok(Value::Null),
        }
    }
}

struct ResultTable {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
    truncated: bool,
    details: Vec<(String, String)>,
}

fn field_label(lang: &str, field: &str) -> String {
    text(lang, &format!("report-field-{}", field.replace('_', "-")))
}

fn cell(value: &Value, lang: &str, key: &str) -> Result<String, Error> {
    match value {
        Value::Null => Ok("—".into()),
        Value::String(value) if value.len() <= 512 && !value.chars().any(char::is_control) => {
            if matches!(key, "metric" | "kind" | "level" | "completeness") {
                let label = text(
                    lang,
                    &format!(
                        "report-value-{}",
                        value.to_ascii_lowercase().replace('_', "-")
                    ),
                );
                return Ok(if label.is_empty() {
                    value.clone()
                } else {
                    label
                });
            }
            Ok(value.clone())
        }
        Value::Number(value) => Ok(value.to_string()),
        _ => Err(Error::Unavailable),
    }
}

impl ResultTable {
    /// Only called with a receipt that passed signature, ownership and pinned-schema checks.
    fn new(report: Report, value: &Value, lang: &str) -> Result<Self, Error> {
        const MAX_ROWS: usize = 100;
        if !report.matches_params(value)
            || !control::result_schema::valid_success(report.operation(), 1, value)
        {
            return Err(Error::Unavailable);
        }
        let (array, columns) = report.table();
        let rows = value[array].as_array().ok_or(Error::Unavailable)?;
        let details = match report {
            Report::Analytics(_) => &["metric_revision", "watermark", "completeness"][..],
            Report::Metrics => &["metric"],
            _ => &[],
        };
        Ok(Self {
            columns: columns.iter().map(|key| field_label(lang, key)).collect(),
            rows: rows
                .iter()
                .take(MAX_ROWS)
                .map(|row| {
                    columns
                        .iter()
                        .map(|key| cell(&row[*key], lang, key))
                        .collect()
                })
                .collect::<Result<_, _>>()?,
            truncated: rows.len() > MAX_ROWS,
            details: details
                .iter()
                .map(|key| Ok((field_label(lang, key), cell(&value[*key], lang, key)?)))
                .collect::<Result<_, Error>>()?,
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ReportSelection {
    lang: Option<String>,
    request: Option<Uuid>,
}

#[derive(Template)]
#[template(
    path = "admin/game-report.html",
    config = "src/console/templates/askama.toml"
)]
struct ReportPage {
    lang: &'static str,
    title: String,
    path: String,
    nav: Vec<panels::Link>,
    reports: Vec<panels::Link>,
    state: &'static str,
    targets: Vec<(String, String)>,
    filters: &'static [&'static str],
    ranges: &'static [&'static str],
    csrf: String,
    poll: Option<String>,
    continuation: Option<Uuid>,
    last_update: Option<String>,
    table: Option<ResultTable>,
    log_remaining_ms: Option<i64>,
    logs: bool,
    alerts: bool,
    price: bool,
}

impl ReportPage {
    fn tr(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn field(&self, key: &str) -> String {
        field_label(self.lang, key)
    }

    fn choice(&self, value: &str) -> String {
        text(
            self.lang,
            &format!("report-value-{}", value.replace('_', "-")),
        )
    }

    fn metrics(&self) -> &'static [&'static str] {
        METRICS
    }

    fn levels(&self) -> &'static [&'static str] {
        LEVELS
    }
}

pub(super) async fn links<P: Permissions>(
    permissions: &P,
    actor: CheckContext,
    lang: &str,
) -> Vec<panels::Link> {
    let mut links = Vec::new();
    for (sample, operations) in [
        (
            Report::Analytics(Analytics::GoldSupply),
            &["analytics.query"][..],
        ),
        (Report::Metrics, &["ops.metrics.series", "ops.alerts.list"]),
        (Report::Logs, &["ops.logs.tail"]),
    ] {
        if let Ok(permission) = sample.permission()
            && permissions.check_report(actor, permission).await.is_ok()
        {
            links.extend(
                Report::all()
                    .filter(|report| operations.contains(&report.operation()))
                    .map(|report| panels::Link {
                        label: report.title(lang),
                        url: format!("{}?lang={lang}", report.path()),
                    }),
            );
        }
    }
    links
}

pub(super) fn routes<P: Permissions>(console: Console<P, StoredChannel>) -> Router {
    Router::new()
        .route(
            "/console/reports/{report}",
            get(page::<P>).post(submit::<P>),
        )
        .with_state(Arc::new(console))
}

async fn authorized_report<P: Permissions>(
    console: &Console<P, StoredChannel>,
    actor: CheckContext,
    slug: &str,
) -> Result<Report, Response> {
    if !console.enabled {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    let report = Report::all()
        .find(|report| report.id() == slug)
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    let permission = report.permission().map_err(IntoResponse::into_response)?;
    console
        .permissions
        .check_report(actor, permission)
        .await
        .map_err(IntoResponse::into_response)?;
    Ok(report)
}

async fn page<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    session: Option<Extension<BrowserSession>>,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    Path(slug): Path<String>,
    Query(selection): Query<ReportSelection>,
) -> Result<Response, Response> {
    let report = authorized_report(&console, actor, &slug).await?;
    let language = lang(
        &headers,
        chrome.as_deref(),
        &Selection {
            lang: selection.lang,
            ..Selection::default()
        },
    );
    let path = report.path();
    let enabled = console.channel.phase2_enabled(report.operation());
    let mut page = ReportPage {
        lang: language,
        title: report.title(language),
        path: path.clone(),
        nav: navigation(&console.permissions, actor, language).await,
        reports: links(&console.permissions, actor, language).await,
        state: if enabled {
            "unavailable"
        } else {
            "report-disabled"
        },
        targets: vec![],
        filters: report.filters(),
        ranges: match report {
            Report::Alerts => &[],
            Report::Analytics(_) => &["1h", "24h", "7d"],
            _ => &["1h", "24h"],
        },
        csrf: String::new(),
        poll: None,
        continuation: None,
        last_update: None,
        table: None,
        log_remaining_ms: None,
        logs: report == Report::Logs,
        alerts: report == Report::Alerts,
        price: report == Report::Analytics(Analytics::MarketPrice),
    };
    if enabled {
        if let Ok(targets) = console.channel.phase2_targets(report.operation()).await {
            page.targets = targets
                .into_iter()
                .filter_map(|target| {
                    let selector = target
                        .node_id
                        .map(|id| (true, id))
                        .or_else(|| target.world_id.map(|id| (false, id)));
                    match selector {
                        Some((node, id)) if report.accepts_target(node) => Some((
                            format!("{}:{id}", if node { "node" } else { "world" }),
                            format!(
                                "{} · {id}",
                                text(language, if node { "report-node" } else { "report-world" })
                            ),
                        )),
                        None if report == Report::Alerts => {
                            Some(("global".to_owned(), text(language, "report-global-alerts")))
                        }
                        _ => None,
                    }
                })
                .collect();
        }
        record_console_inventory(
            &console.pool,
            actor,
            "console-report-targets",
            page.targets.len(),
        )
        .await
        .map_err(IntoResponse::into_response)?;
        if !page.targets.is_empty() {
            let session = session.ok_or_else(|| Error::Denied.into_response())?;
            page.csrf = session
                .csrf_token()
                .await
                .map_err(|_| Error::Unavailable.into_response())?;
            page.state = "report-ready";
        }
        if let Some(id) = selection.request.filter(|id| id.get_version_num() == 7) {
            page.poll = Some(format!("{path}?lang={language}&request={id}"));
            match console
                .channel
                .phase2_result(actor.account, report.operation(), id)
                .await
            {
                Ok(Phase2Result::Pending) => page.state = "pending",
                Ok(Phase2Result::Unavailable) | Err(_) => page.state = "unavailable",
                Ok(Phase2Result::Refused) => page.state = "report-refused",
                Ok(Phase2Result::Succeeded {
                    target,
                    params,
                    value,
                    completed,
                    ..
                }) if report.matches_params(&params) => {
                    page.apply_result(
                        report,
                        &params,
                        &value,
                        completed,
                        OffsetDateTime::now_utc(),
                    );
                    if page.table.is_some() {
                        super::record_console_view(
                            &console.pool,
                            actor,
                            id,
                            report.id(),
                            json!(target),
                        )
                        .await
                        .map_err(|_| Error::Unavailable.into_response())?;
                        if report == Report::Logs {
                            page.expire_logs(completed, OffsetDateTime::now_utc());
                        }
                        if report == Report::Alerts
                            && alert_cursor(&value).is_some()
                            && !page.csrf.is_empty()
                        {
                            page.continuation = Some(id);
                        }
                    }
                }
                Ok(Phase2Result::Succeeded { .. }) => page.state = "report-refused",
            }
        }
    }
    Ok(oteryn_web::render(&page))
}

pub(super) enum Phase2Result {
    Pending,
    Unavailable,
    Refused,
    Succeeded {
        owner: Box<control::commands::ReceiptOwner>,
        target: control::Target,
        params: Value,
        value: Value,
        completed: OffsetDateTime,
    },
}

impl ReportPage {
    fn apply_result(
        &mut self,
        report: Report,
        params: &Value,
        value: &Value,
        completed: OffsetDateTime,
        now: OffsetDateTime,
    ) {
        if report == Report::Metrics && params["metric"] != value["metric"] {
            self.state = "report-refused";
            return;
        }
        let updated = match report {
            Report::Analytics(_) => value["watermark"]
                .as_str()
                .and_then(|stamp| OffsetDateTime::parse(stamp, &Rfc3339).ok())
                .filter(|at| *at <= completed),
            _ => Some(completed),
        };
        self.last_update =
            updated.and_then(|at| at.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok());
        self.table = None;
        self.log_remaining_ms = None;
        let Some(updated) = updated else {
            self.state = "report-freshness-unknown";
            return;
        };
        if !receipt_fresh(updated, now) {
            self.state = "stale";
            return;
        }
        match ResultTable::new(report, value, self.lang) {
            Ok(mut table) => {
                for key in ["from", "to"] {
                    if let Some(stamp) = params[key].as_str()
                        && let Ok(at) = OffsetDateTime::parse(stamp, &Rfc3339)
                        && let Ok(utc) = at.to_offset(time::UtcOffset::UTC).format(&Rfc3339)
                    {
                        table.details.push((field_label(self.lang, key), utc));
                    }
                }
                self.state = if report == Report::Alerts && alert_cursor(value).is_some() {
                    "report-value-partial"
                } else {
                    "fresh"
                };
                self.table = Some(table);
                if report == Report::Logs {
                    self.expire_logs(completed, now);
                }
            }
            Err(_) => self.state = "report-refused",
        }
    }

    fn expire_logs(&mut self, completed: OffsetDateTime, now: OffsetDateTime) {
        self.log_remaining_ms = receipt_remaining_ms(completed, now);
        if self.log_remaining_ms.is_none() {
            self.state = "stale";
            self.table = None;
        }
    }
}

fn alert_cursor(value: &Value) -> Option<&str> {
    value["next_cursor"].as_str()
}

async fn submit<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(slug): Path<String>,
    Form(form): Form<QueryForm>,
) -> Result<Response, Response> {
    let report = authorized_report(&console, actor, &slug).await?;
    let language = if form.lang.as_deref() == Some("en") {
        "en"
    } else {
        "pl"
    };
    let path = report.path();
    if !console.channel.phase2_enabled(report.operation()) {
        return Ok(Redirect::to(&format!("{path}?lang={language}")).into_response());
    }
    let (target, params) = if let Some(previous) = form.continuation {
        if report != Report::Alerts || previous.get_version_num() != 7 {
            return Err(Error::Invalid.into_response());
        }
        let Phase2Result::Succeeded {
            target,
            mut params,
            value,
            completed,
            ..
        } = console
            .channel
            .phase2_result(actor.account, report.operation(), previous)
            .await
            .map_err(IntoResponse::into_response)?
        else {
            return Err(Error::Unavailable.into_response());
        };
        if !receipt_fresh(completed, OffsetDateTime::now_utc()) {
            return Err(Error::Unavailable.into_response());
        }
        let cursor = alert_cursor(&value).ok_or_else(|| Error::Invalid.into_response())?;
        params["cursor"] = json!(cursor);
        (target, params)
    } else {
        let target = if report == Report::Alerts && form.target == "global" {
            control::Target::default()
        } else {
            let (kind, id) = form
                .target
                .split_once(':')
                .ok_or_else(|| Error::Invalid.into_response())?;
            let is_node = match kind {
                "world" => false,
                "node" => true,
                _ => return Err(Error::Invalid.into_response()),
            };
            if !report.accepts_target(is_node) {
                return Err(Error::Invalid.into_response());
            }
            control::Target {
                world_id: (!is_node).then(|| id.to_owned()),
                node_id: is_node.then(|| id.to_owned()),
                ..control::Target::default()
            }
        };
        let params = report
            .params(&form, OffsetDateTime::now_utc())
            .map_err(IntoResponse::into_response)?;
        (target, params)
    };
    let request = console
        .channel
        .submit_phase2(actor, &session, report.operation(), target, params)
        .await
        .map_err(IntoResponse::into_response)?;
    Ok(Redirect::to(&format!("{path}?lang={language}&request={request}")).into_response())
}

#[cfg(test)]
#[path = "monitoring_tests.rs"]
mod tests;
