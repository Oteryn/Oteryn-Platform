//! Presentation of actor-scoped, signed Game economy query receipts.
use super::{analytics::Analytics, monitoring::Phase2Result, *};
use crate::control::{Target, result_schema};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) const PATH: &str = "/console/analytics/query-charts";
const OPERATION: &str = "analytics.query";
pub(super) const PERMISSION: Permission = Permission::GameAnalyticsRead;
const COMPLETE: &str = "PROVEN_COMPLETE_FOR_DECLARED_DURABLE_SCOPE";
const MAX_ROWS: usize = 100;

fn queries() -> impl Iterator<Item = Analytics> {
    Analytics::ALL
        .into_iter()
        .filter(|query| *query != Analytics::TopWealth)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Gold,
    GoldPerItem,
    Items,
    Trades,
}

impl Unit {
    fn for_column(column: &str) -> Option<Self> {
        match column {
            "gold"
            | "minted_gold"
            | "burned_gold"
            | "gold_volume"
            | "gold_paid_to_npc"
            | "gold_received_from_npc" => Some(Self::Gold),
            "min_unit_price_gold" | "median_unit_price_gold" | "max_unit_price_gold" => {
                Some(Self::GoldPerItem)
            }
            "quantity" | "items_bought_from_npc" | "items_sold_to_npc" => Some(Self::Items),
            "trade_count" => Some(Self::Trades),
            _ => None,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Gold => "adm3-d-unit-gold",
            Self::GoldPerItem => "adm3-d-unit-price",
            Self::Items => "adm3-d-unit-items",
            Self::Trades => "adm3-d-unit-trades",
        }
    }
}

struct Point {
    label: String,
    amount: String,
    share: f64,
}

struct Series {
    metric: &'static str,
    unit: Unit,
    points: Vec<Point>,
}

fn scalar(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

// Keep the original decimal strings. Only the bar geometry is approximate.
fn share(amount: &str, maximum: &str) -> f64 {
    if maximum == "0" {
        return 0.0;
    }
    let leading = |digits: &str| {
        let prefix = &digits[..digits.len().min(15)];
        prefix.parse::<f64>().unwrap_or_default() / 10_f64.powi(prefix.len() as i32 - 1)
    };
    let exponent = maximum.len().saturating_sub(amount.len()).min(324);
    (leading(amount) / leading(maximum) * 10_f64.powi(-(exponent as i32))).min(1.0)
}

fn chart_series(query: Analytics, rows: &[Value]) -> Vec<Series> {
    let columns = query.columns();
    columns
        .iter()
        .filter_map(|&metric| {
            let unit = Unit::for_column(metric)?;
            let maximum = rows
                .iter()
                .flat_map(|row| columns.iter().map(move |&key| (row, key)))
                .filter(|&(_, key)| Unit::for_column(key) == Some(unit))
                .filter_map(|(row, key)| row[key].as_str())
                .max_by_key(|digits| (digits.len(), *digits))
                .unwrap_or("0");
            let points = rows
                .iter()
                .map(|row| {
                    let amount = scalar(&row[metric]);
                    Point {
                        label: columns
                            .iter()
                            .filter(|key| Unit::for_column(key).is_none())
                            .map(|key| scalar(&row[*key]))
                            .collect::<Vec<_>>()
                            .join(" · "),
                        share: share(&amount, maximum),
                        amount,
                    }
                })
                .collect();
            Some(Series {
                metric,
                unit,
                points,
            })
        })
        .collect()
}

#[derive(Default)]
struct Evidence {
    watermark: Option<String>,
    completeness: Option<String>,
    revision: Option<String>,
    world: Option<String>,
    scope: Vec<(&'static str, String)>,
    series: Option<Vec<Series>>,
    truncated: bool,
}

impl Evidence {
    fn from_receipt(
        query: Analytics,
        target: &Target,
        params: &Value,
        value: &Value,
        completed: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<Self, Error> {
        if params["query_id"].as_str() != Some(query.id())
            || !result_schema::valid_operation_result(OPERATION, 1, params, value)
            || !result_schema::matches_detail_target(OPERATION, target, value)
        {
            return Err(Error::Invalid);
        }
        let stamp = |value: &Value| OffsetDateTime::parse(value.as_str()?, &Rfc3339).ok();
        let watermark = stamp(&value["watermark"]).filter(|at| *at <= completed && *at <= now);
        let completeness = value["completeness"].as_str();
        let mut evidence =
            Self {
                watermark: watermark
                    .and_then(|at| at.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok()),
                completeness: completeness.map(str::to_owned),
                revision: value["metric_revision"].as_str().map(str::to_owned),
                world: target.world_id.clone(),
                scope: ["from", "to"]
                    .into_iter()
                    .filter_map(|key| {
                        let utc = stamp(&params[key])?
                            .to_offset(time::UtcOffset::UTC)
                            .format(&Rfc3339)
                            .ok()?;
                        Some((key, utc))
                    })
                    .chain(query.filters().iter().filter_map(|&key| {
                        params["params"].get(key).map(|value| (key, scalar(value)))
                    }))
                    .collect(),
                ..Self::default()
            };
        if completeness == Some(COMPLETE)
            && watermark.is_some_and(|at| now - at < time::Duration::minutes(1))
        {
            let rows = value["rows"].as_array().ok_or(Error::Invalid)?;
            evidence.series = Some(if rows.is_empty() {
                vec![]
            } else {
                chart_series(query, &rows[..rows.len().min(MAX_ROWS)])
            });
            evidence.truncated = rows.len() > MAX_ROWS;
        }
        Ok(evidence)
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ChartSelection {
    lang: Option<String>,
    query: Option<String>,
    request: Option<Uuid>,
    #[serde(default)]
    unavailable: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    _csrf: String,
    lang: String,
    query: String,
    target: String,
    range: String,
    item_type_id: Option<String>,
    npc_type_id: Option<String>,
    source: Option<String>,
}

impl Submission {
    fn params(&self, query: Analytics, now: OffsetDateTime) -> Result<Value, Error> {
        let (hours, grain) = match self.range.as_str() {
            "1h" => (1, "minute"),
            "24h" => (24, "hour"),
            "7d" => (168, "day"),
            _ => return Err(Error::Invalid),
        };
        let to = now.replace_nanosecond(0).map_err(|_| Error::Invalid)?;
        let from = (to - time::Duration::hours(hours))
            .format(&Rfc3339)
            .map_err(|_| Error::Invalid)?;
        let to = to.format(&Rfc3339).map_err(|_| Error::Invalid)?;
        let item_type = self
            .item_type_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::parse::<u32>)
            .transpose()
            .map_err(|_| Error::Invalid)?;
        let mut filters = serde_json::Map::new();
        for (key, value) in [
            ("item_type_id", json!(item_type)),
            (
                "npc_type_id",
                json!(
                    self.npc_type_id
                        .as_deref()
                        .filter(|value| !value.is_empty())
                ),
            ),
            (
                "source",
                json!(self.source.as_deref().filter(|value| !value.is_empty())),
            ),
        ] {
            if value.is_null() {
                continue;
            }
            if !query.filters().contains(&key)
                || value
                    .as_str()
                    .is_some_and(|s| s.len() > 128 || s.chars().any(char::is_control))
            {
                return Err(Error::Invalid);
            }
            filters.insert(key.to_owned(), value);
        }
        Ok(
            json!({ "query_id": query.id(), "params": filters, "from": from, "to": to, "grain": grain }),
        )
    }
}

fn named_query(id: &str) -> Result<Analytics, Error> {
    queries()
        .find(|query| query.id() == id)
        .ok_or(Error::Invalid)
}

#[derive(Template)]
#[template(
    path = "admin/economy_query_charts.html",
    config = "src/console/templates/askama.toml"
)]
struct ChartPage {
    lang: &'static str,
    title: String,
    nav: Vec<panels::Link>,
    queries: Vec<(&'static str, panels::Link)>,
    query: &'static str,
    filters: &'static [&'static str],
    price: bool,
    targets: Vec<String>,
    csrf: Option<String>,
    poll: Option<String>,
    state: &'static str,
    evidence: Evidence,
}

impl ChartPage {
    fn tr(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn field(&self, key: &str) -> String {
        self.tr(&format!("report-field-{}", key.replace('_', "-")))
    }

    fn completeness(&self, value: &str) -> String {
        self.tr(&format!(
            "report-value-{}",
            value.to_ascii_lowercase().replace('_', "-")
        ))
    }
}

pub(super) fn routes<P: Permissions>(console: Console<P, StoredChannel>) -> Router {
    Router::new()
        .route(
            "/console/analytics/query-charts",
            get(page::<P>).post(submit::<P>),
        )
        .with_state(Arc::new(console))
}

async fn authorize<P: Permissions>(
    console: &Console<P, StoredChannel>,
    actor: CheckContext,
) -> Result<(), Response> {
    if !console.enabled {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    console
        .permissions
        .check_report(actor, PERMISSION)
        .await
        .map_err(IntoResponse::into_response)
}

async fn page<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    session: Option<Extension<BrowserSession>>,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    Query(selection): Query<ChartSelection>,
) -> Result<Response, Response> {
    authorize(&console, actor).await?;
    let language = lang(
        &headers,
        chrome.as_deref(),
        &Selection {
            lang: selection.lang,
            ..Selection::default()
        },
    );
    let query = named_query(selection.query.as_deref().unwrap_or("gold_supply"))
        .map_err(IntoResponse::into_response)?;
    let request_url = |id| format!("{PATH}?lang={language}&query={}&request={id}", query.id());
    let mut page = ChartPage {
        lang: language,
        title: text(language, "adm3-d-title"),
        nav: navigation(&console.permissions, actor, language).await,
        queries: queries()
            .map(|query| {
                (
                    query.id(),
                    panels::Link {
                        label: text(
                            language,
                            &format!("report-{}", query.id().replace('_', "-")),
                        ),
                        url: format!("{PATH}?lang={language}&query={}", query.id()),
                    },
                )
            })
            .collect(),
        query: query.id(),
        filters: query.filters(),
        price: query == Analytics::MarketPrice,
        targets: vec![],
        csrf: None,
        poll: None,
        state: "unavailable",
        evidence: Evidence::default(),
    };
    if let Ok(targets) = console.channel.phase2_targets(OPERATION).await {
        page.targets = targets
            .into_iter()
            .filter_map(|target| target.world_id)
            .collect();
        page.targets.sort_unstable();
        page.targets.dedup();
        record_console_inventory(
            &console.pool,
            actor,
            "adm3-d-chart-targets",
            page.targets.len(),
        )
        .await
        .map_err(IntoResponse::into_response)?;
        if !page.targets.is_empty()
            && let Some(Extension(session)) = session
        {
            page.csrf = Some(
                session
                    .csrf_token()
                    .await
                    .map_err(|_| Error::Unavailable.into_response())?,
            );
            if !selection.unavailable {
                page.state = "report-ready";
            }
        }
    }
    if let Some(id) = selection.request.filter(|id| id.get_version_num() == 7) {
        page.poll = Some(request_url(id));
        match console
            .channel
            .phase2_result(actor.account, OPERATION, id)
            .await
        {
            Ok(Phase2Result::Pending) => page.state = "pending",
            Ok(Phase2Result::Refused) => page.state = "report-refused",
            Ok(Phase2Result::Succeeded {
                target,
                params,
                value,
                completed,
                ..
            }) => {
                match Evidence::from_receipt(
                    query,
                    &target,
                    &params,
                    &value,
                    completed,
                    OffsetDateTime::now_utc(),
                ) {
                    Ok(evidence) => {
                        record_console_view(
                            &console.pool,
                            actor,
                            id,
                            query.id(),
                            json!({"scope": target, "watermark": evidence.watermark}),
                        )
                        .await
                        .map_err(|_| Error::Unavailable.into_response())?;
                        page.state = if evidence.series.is_some() {
                            "fresh"
                        } else {
                            "unavailable"
                        };
                        page.evidence = evidence;
                    }
                    Err(_) => page.state = "report-refused",
                }
            }
            Ok(Phase2Result::Unavailable) | Err(_) => page.state = "unavailable",
        }
        if page.evidence.watermark.is_none() && page.state == "unavailable" {
            page.evidence.watermark =
                saved_watermark(&console.pool, actor.account, query, id).await;
        }
    }
    Ok(oteryn_web::render(&page))
}

// A prior audited view can supply its timestamp after live receipt verification is unavailable.
async fn saved_watermark(pool: &PgPool, actor: Uuid, query: Analytics, id: Uuid) -> Option<String> {
    let (watermark, completed): (String, String) = sqlx::query_as(
        "SELECT COALESCE(a.after->>'watermark', result.payload->'result'->>'watermark'), result.payload->>'completed_at'
         FROM audit_log a
         JOIN admin_control_requests r ON r.request_id=a.request_id AND r.actor=a.actor
         JOIN admin_control_results result ON result.request_id=r.request_id AND result.agent_id=r.agent_id
         WHERE a.actor=$1 AND a.request_id=$2 AND a.action='console.viewed' AND a.target=$3
            AND r.operation=$4 AND r.params->>'query_id'=$3 AND r.kind='query'
            AND r.operation_version=1 AND r.status='succeeded' AND NOT r.dry_run
            AND result.status='succeeded'
         ORDER BY a.created_at DESC LIMIT 1",
    )
    .bind(actor)
    .bind(id)
    .bind(query.id())
    .bind(OPERATION)
    .fetch_optional(pool)
    .await
    .ok()??;
    let watermark = OffsetDateTime::parse(&watermark, &Rfc3339).ok()?;
    let completed = OffsetDateTime::parse(&completed, &Rfc3339).ok()?;
    if watermark > completed || watermark > OffsetDateTime::now_utc() {
        return None;
    }
    watermark
        .to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .ok()
}

fn submission_redirect(url: &str, result: Result<Uuid, Error>) -> Result<Response, Response> {
    match result {
        Ok(request) => Ok(Redirect::to(&format!("{url}&request={request}")).into_response()),
        Err(Error::Unavailable) => {
            Ok(Redirect::to(&format!("{url}&unavailable=true")).into_response())
        }
        Err(error) => Err(error.into_response()),
    }
}

async fn submit<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    _: Extension<oteryn_web::csrf::Verified>,
    Form(form): Form<Submission>,
) -> Result<Response, Response> {
    authorize(&console, actor).await?;
    let query = named_query(&form.query).map_err(IntoResponse::into_response)?;
    let language = if form.lang == "en" { "en" } else { "pl" };
    let url = format!("{PATH}?lang={language}&query={}", query.id());
    if !console.channel.phase2_enabled(OPERATION) {
        return submission_redirect(&url, Err(Error::Unavailable));
    }
    let params = form
        .params(query, OffsetDateTime::now_utc())
        .map_err(IntoResponse::into_response)?;
    let target = Target {
        world_id: Some(form.target),
        ..Target::default()
    };
    let result = console
        .channel
        .submit_phase2(actor, &session, OPERATION, target, params)
        .await;
    submission_redirect(&url, result)
}

#[cfg(test)]
#[path = "economy_query_charts_tests.rs"]
mod tests;
