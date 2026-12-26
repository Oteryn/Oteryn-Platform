//! One overview of the stored game analytics of a World, with a staff refresh.
use super::{
    analytics::Analytics,
    analytics_history::{self as history, Bucket, Form, Grain, Latest, Progress},
    *,
};
use crate::control::catalog;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use time::{
    Date, Duration as Span, OffsetDateTime, UtcOffset, format_description::well_known::Iso8601,
};

pub(super) const PATH: &str = "/console/analytics/overview";
pub(super) const PERMISSION: Permission = Permission::GameAnalyticsRead;
const MAX_DAYS: i64 = 400;
const HOURLY_DAYS: i64 = 30;
const MAX_ROWS: usize = 500;
const MAX_RANKED: usize = 25;
/// The plot of the shared 600 by 151 chart.
const PLOT: (f64, f64, f64) = (24.0, 552.0, 109.0);

struct Mark {
    x: String,
    y: String,
    width: String,
    height: String,
    zero: bool,
}

struct Chart {
    metric: &'static str,
    newest: Option<(String, String)>,
    maximum: String,
    marks: Vec<Mark>,
}

struct Ranked {
    label: String,
    amount: String,
    share: String,
}

struct Row {
    bucket: String,
    cells: Vec<String>,
    coverage: String,
    watermark: Option<String>,
    observed: String,
    revision: String,
}

enum Line {
    Data(Row),
    Gap { from: String, to: String },
}

struct Attempt {
    state: String,
    code: Option<String>,
    empty: bool,
    at: String,
    watermark: Option<String>,
}

struct Card {
    form: Form,
    item: Option<String>,
    link: Option<String>,
    attempt: Option<Attempt>,
    charts: Vec<Chart>,
    ranked: Vec<Ranked>,
    ranked_at: Option<String>,
    lines: Vec<Line>,
    truncated: bool,
    partial: bool,
    known: usize,
    slots: usize,
    first: String,
    last: String,
    coverage: Option<String>,
    /// The time and its age. `None` is a null frontier.
    frontier: Option<(String, String)>,
    fetched: Option<(String, String)>,
}

fn utc(at: OffsetDateTime) -> String {
    let at = at.to_offset(UtcOffset::UTC);
    let (date, hour, minute) = (at.date(), at.hour(), at.minute());
    format!("{date} {hour:02}:{minute:02}")
}

fn label(grain: Grain, at: OffsetDateTime) -> String {
    match grain {
        Grain::Hour => utc(at),
        Grain::Day => at.to_offset(UtcOffset::UTC).date().to_string(),
    }
}

/// Neutral units, so both languages read the same.
fn age(now: OffsetDateTime, at: OffsetDateTime) -> String {
    let minutes = (now - at).whole_minutes().max(0);
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    if days > 0 {
        format!("{days} d {hours} h")
    } else if hours > 0 {
        format!("{hours} h {minutes} min")
    } else {
        format!("{minutes} min")
    }
}

/// The exact total of one metric in a bucket. A null, a missing field or an
/// overflow is no measurement, so the chart shows a gap.
fn total(rows: &[Value], metric: &str) -> Option<u128> {
    rows.iter().try_fold(0_u128, |sum, row| {
        sum.checked_add(row[metric].as_str()?.parse::<u128>().ok()?)
    })
}

// Only the geometry is approximate. The text keeps the exact value.
fn share(amount: u128, maximum: u128) -> f64 {
    if maximum == 0 {
        0.0
    } else {
        (amount as f64 / maximum as f64).clamp(0.0, 1.0)
    }
}

fn cell(value: &Value) -> String {
    match value {
        Value::Null => "—".to_owned(),
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().map(cell).collect::<Vec<_>>().join(" / "),
        other => other.to_string(),
    }
}

/// Game reports session length in milliseconds.
fn clock(milliseconds: u128) -> String {
    let seconds = milliseconds / 1000;
    format!(
        "{}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn shown(form: Form, metric: &str, value: u128) -> String {
    if form == Form::SessionLength && metric == "value" {
        format!("{value} ms ({})", clock(value))
    } else {
        value.to_string()
    }
}

/// Columns of the table after the bucket, in Game's own field names.
fn columns(form: Form) -> Vec<&'static str> {
    let mut columns = form.labels().to_vec();
    columns.extend(form.metrics());
    if form == Form::SessionLength {
        columns.extend(["samples", "length_bins"]);
    }
    columns
}

/// The part of the selected range that this form can have buckets for.
fn window(
    form: Form,
    (from, to): (OffsetDateTime, OffsetDateTime),
    now: OffsetDateTime,
) -> (OffsetDateTime, OffsetDateTime) {
    let grain = form.grain();
    let open = if form.activity() {
        grain.floor(now)
    } else {
        grain.floor(now) + grain.step()
    };
    let to = to.min(open);
    let from = match grain {
        Grain::Hour => from.max(to - Span::days(HOURLY_DAYS)),
        Grain::Day => from,
    };
    (from.min(to), to)
}

const fn ranking(form: Form) -> bool {
    matches!(
        form,
        Form::Economy(Analytics::ItemSupply | Analytics::TopWealth)
    )
}

fn charts(form: Form, buckets: &[Bucket], from: OffsetDateTime, slots: usize) -> Vec<Chart> {
    let empty = vec![];
    let (left, span, tall) = PLOT;
    let slot = span / slots.max(1) as f64;
    form.metrics()
        .iter()
        .map(|&metric| {
            let points: Vec<_> = buckets
                .iter()
                .filter_map(|bucket| {
                    let rows = bucket.rows.as_array().unwrap_or(&empty);
                    Some((bucket.bucket, total(rows, metric)?))
                })
                .collect();
            let maximum = points.iter().map(|(_, value)| *value).max().unwrap_or(0);
            let marks = points
                .iter()
                .map(|&(at, value)| {
                    let index = (at - from).whole_seconds() / form.grain().step().whole_seconds();
                    let height = (share(value, maximum) * tall).max(1.0);
                    let width = (slot * 0.8).clamp(0.5, 24.0);
                    let middle = left + (index as f64 + 0.5) * slot;
                    Mark {
                        x: format!(
                            "{:.2}",
                            if value == 0 {
                                middle
                            } else {
                                middle - width / 2.0
                            }
                        ),
                        y: format!("{:.2}", 133.0 - height),
                        width: format!("{width:.2}"),
                        height: format!("{height:.2}"),
                        zero: value == 0,
                    }
                })
                .collect();
            Chart {
                metric,
                newest: points
                    .last()
                    .map(|&(at, value)| (shown(form, metric, value), label(form.grain(), at))),
                maximum: shown(form, metric, maximum),
                marks,
            }
        })
        .collect()
}

/// The largest rows of the newest bucket. Top wealth keeps the rank from Game.
fn ranked(form: Form, bucket: &Bucket) -> Vec<Ranked> {
    let metric = form.metrics()[0];
    let mut rows: Vec<_> = bucket
        .rows
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| Some((row, row[metric].as_str()?.parse::<u128>().ok()?)))
        .collect();
    if form == Form::Economy(Analytics::TopWealth) {
        rows.sort_by_key(|(row, _)| row["rank"].as_u64());
    } else {
        rows.sort_by_key(|(_, amount)| std::cmp::Reverse(*amount));
    }
    let maximum = rows.iter().map(|(_, amount)| *amount).max().unwrap_or(0);
    rows.into_iter()
        .take(MAX_RANKED)
        .map(|(row, amount)| Ranked {
            label: form
                .labels()
                .iter()
                .map(|key| cell(&row[*key]))
                .collect::<Vec<_>>()
                .join(" · "),
            amount: amount.to_string(),
            share: format!("{:.4}", share(amount, maximum)),
        })
        .collect()
}

/// Newest first, with each run of absent buckets as its own line.
fn lines(
    form: Form,
    buckets: &[Bucket],
    (from, to): (OffsetDateTime, OffsetDateTime),
    coverage: impl Fn(&str) -> String,
) -> (Vec<Line>, bool) {
    let grain = form.grain();
    let step = grain.step();
    let columns = columns(form);
    let gap = |start: OffsetDateTime, end: OffsetDateTime| Line::Gap {
        from: label(grain, start),
        to: label(grain, end - step),
    };
    let mut lines = Vec::new();
    let mut end = to;
    let mut rows = 0;
    for bucket in buckets.iter().rev() {
        if bucket.bucket + step < end {
            lines.push(gap(bucket.bucket + step, end));
        }
        end = bucket.bucket;
        for row in bucket.rows.as_array().into_iter().flatten() {
            if rows == MAX_ROWS {
                return (lines, true);
            }
            rows += 1;
            lines.push(Line::Data(Row {
                bucket: label(grain, bucket.bucket),
                cells: columns.iter().map(|key| cell(&row[*key])).collect(),
                coverage: coverage(&bucket.completeness),
                watermark: bucket.watermark.map(utc),
                observed: utc(bucket.observed_at),
                revision: bucket.metric_revision.clone(),
            }));
        }
    }
    if from < end && !buckets.is_empty() {
        lines.push(gap(from, end));
    }
    (lines, false)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct OverviewSelection {
    lang: Option<String>,
    world: Option<String>,
    from: Option<String>,
    to: Option<String>,
    item: Option<String>,
    notice: Option<String>,
}

fn item_type(value: Option<&str>) -> Result<Option<u32>, Error> {
    value
        .filter(|value| !value.is_empty())
        .map(str::parse)
        .transpose()
        .map_err(|_| Error::Invalid)
}

/// Whole UTC days, both ends included. The default is the last 30 days.
fn range(selection: &OverviewSelection, now: OffsetDateTime) -> Result<(Date, Date), Error> {
    let day = |value: &Option<String>| {
        value
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(|value| Date::parse(value, &Iso8601::DATE).map_err(|_| Error::Invalid))
            .transpose()
    };
    let today = now.to_offset(UtcOffset::UTC).date();
    let to = day(&selection.to)?.unwrap_or(today);
    let from = match day(&selection.from)? {
        Some(from) => from,
        None => to.checked_sub(Span::days(29)).ok_or(Error::Invalid)?,
    };
    if from > to || to > today || (to - from).whole_days() >= MAX_DAYS {
        return Err(Error::Invalid);
    }
    Ok((from, to))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshForm {
    _csrf: String,
    lang: String,
    world: String,
    item_type_id: Option<String>,
}

#[derive(Template)]
#[template(
    path = "admin/analytics_overview.html",
    config = "src/console/templates/askama.toml"
)]
struct OverviewPage {
    lang: &'static str,
    title: String,
    nav: Vec<panels::Link>,
    worlds: BTreeSet<String>,
    world: Option<String>,
    items: Vec<String>,
    item: String,
    from: Date,
    to: Date,
    today: Date,
    csrf: Option<String>,
    offered: bool,
    notice: Option<&'static str>,
    running: Option<(bool, i64, i64)>,
    cards: Vec<Card>,
}

impl OverviewPage {
    fn tr(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn name(&self, form: &Form) -> String {
        self.tr(&format!("ana-form-{}", form.id().replace('_', "-")))
    }

    fn note(&self, form: &Form) -> String {
        self.tr(&format!("ana-note-{}", form.id().replace('_', "-")))
    }

    fn metric(&self, form: &Form, metric: &str) -> String {
        if metric == "value" {
            self.name(form)
        } else {
            self.field(metric)
        }
    }

    fn field(&self, key: &str) -> String {
        let key = key.replace('_', "-");
        let own = self.tr(&format!("ana-field-{key}"));
        if own.is_empty() {
            self.tr(&format!("report-field-{key}"))
        } else {
            own
        }
    }

    fn columns(&self, form: &Form) -> Vec<String> {
        columns(*form)
            .into_iter()
            .map(|key| self.metric(form, key))
            .collect()
    }

    fn attempt(&self, state: &str) -> String {
        self.tr(&format!("ana-state-{state}"))
    }
}

fn coverage(lang: &str, value: &str) -> String {
    text(
        lang,
        &format!(
            "report-value-{}",
            value.to_ascii_lowercase().replace('_', "-")
        ),
    )
}

pub(super) fn routes<P: Permissions>(console: Console<P, StoredChannel>) -> Router {
    if !console.channel.store.phase2().activity() {
        return Router::new();
    }
    Router::new()
        .route(
            "/console/analytics/overview",
            get(page::<P>).post(submit::<P>),
        )
        .route("/console/analytics/overview.css", get(stylesheet::<P>))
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

/// The staff chart styles. Their own route follows the statistics pages.
async fn stylesheet<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
) -> Result<Response, Response> {
    authorize(&console, actor).await?;
    Ok((
        [(axum::http::header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../../../../templates/admin/charts/charts.css"),
    )
        .into_response())
}

async fn card(
    pool: &PgPool,
    page: &OverviewPage,
    world: &str,
    form: Form,
    range: (OffsetDateTime, OffsetDateTime),
    now: OffsetDateTime,
    attempts: &[Latest],
) -> Result<Card, Error> {
    let (lang, item) = (page.lang, page.item.as_str());
    let price = form == Form::Economy(Analytics::MarketPrice);
    let (from, to) = window(form, range, now);
    let slots = usize::try_from((to - from).whole_seconds() / form.grain().step().whole_seconds())
        .map_err(|_| Error::Invalid)?;
    let limit = if ranking(form) { 1 } else { i64::MAX };
    let stored = history::buckets(
        pool,
        world,
        form,
        if price { item } else { "" },
        (from, to),
        limit,
    )
    .await?;
    let (lines, truncated) = if ranking(form) {
        (vec![], false)
    } else {
        lines(form, &stored, (from, to), |value| coverage(lang, value))
    };
    let newest = stored.last();
    let frontier = stored.iter().filter_map(|bucket| bucket.watermark).max();
    Ok(Card {
        form,
        item: (price && !item.is_empty()).then(|| item.to_owned()),
        link: match form {
            Form::Economy(query) if query != Analytics::TopWealth => Some(format!(
                "{}?lang={lang}&query={}",
                economy_query_charts::PATH,
                query.id()
            )),
            _ => None,
        },
        attempt: attempts
            .iter()
            .find(|attempt| attempt.query_id == form.id())
            .map(|attempt| Attempt {
                state: attempt.state.clone(),
                code: attempt.code.clone(),
                empty: attempt.completeness.as_deref() == Some("UNKNOWN"),
                at: utc(attempt.changed_at),
                watermark: attempt.watermark.map(utc),
            }),
        charts: if ranking(form) || stored.is_empty() {
            vec![]
        } else {
            charts(form, &stored, from, slots)
        },
        ranked: newest
            .filter(|_| ranking(form))
            .map(|bucket| ranked(form, bucket))
            .unwrap_or_default(),
        ranked_at: newest
            .filter(|_| ranking(form))
            .map(|bucket| label(form.grain(), bucket.bucket)),
        lines,
        truncated,
        partial: stored
            .iter()
            .any(|bucket| bucket.completeness == "PARTIAL" || bucket.completeness == "UNKNOWN"),
        known: stored.len(),
        slots,
        first: label(form.grain(), from),
        last: label(form.grain(), (to - form.grain().step()).max(from)),
        coverage: newest.map(|bucket| coverage(lang, &bucket.completeness)),
        frontier: frontier.map(|at| (utc(at), age(now, at))),
        fetched: newest.map(|bucket| (utc(bucket.observed_at), age(now, bucket.observed_at))),
    })
}

async fn page<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    session: Option<Extension<BrowserSession>>,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    Query(selection): Query<OverviewSelection>,
) -> Result<Response, Response> {
    authorize(&console, actor).await?;
    let language = lang(
        &headers,
        chrome.as_deref(),
        &Selection {
            lang: selection.lang.clone(),
            ..Selection::default()
        },
    );
    let view = overview(&console, actor, session, language, &selection)
        .await
        .map_err(IntoResponse::into_response)?;
    Ok(oteryn_web::render(&view))
}

async fn overview<P: Permissions>(
    console: &Console<P, StoredChannel>,
    actor: CheckContext,
    session: Option<Extension<BrowserSession>>,
    language: &'static str,
    selection: &OverviewSelection,
) -> Result<OverviewPage, Error> {
    let now = OffsetDateTime::now_utc();
    let (from, to) = range(selection, now)?;
    let mut live = BTreeSet::new();
    for version in [catalog::PHASE2_VERSION, catalog::ACTIVITY_VERSION] {
        if let Ok(worlds) = history::worlds(&console.channel, version).await {
            live.extend(worlds);
        }
    }
    let mut worlds = history::stored_worlds(&console.pool).await?;
    worlds.extend(live.iter().cloned());
    let world = match selection.world.as_deref().filter(|world| !world.is_empty()) {
        Some(world) if worlds.contains(world) => Some(world.to_owned()),
        Some(_) => return Err(Error::Invalid),
        None => worlds.first().cloned(),
    };
    let mut page = OverviewPage {
        lang: language,
        title: text(language, "ana-title"),
        nav: navigation(&console.permissions, actor, language).await,
        offered: world.as_ref().is_some_and(|world| live.contains(world)),
        worlds,
        world,
        items: vec![],
        item: String::new(),
        from,
        to,
        today: now.date(),
        csrf: None,
        notice: match selection.notice.as_deref() {
            Some("busy") => Some("ana-notice-busy"),
            Some("unavailable") => Some("ana-notice-unavailable"),
            _ => None,
        },
        running: None,
        cards: vec![],
    };
    let Some(world) = page.world.clone() else {
        return Ok(page);
    };
    if page.offered
        && let Some(Extension(session)) = session
    {
        page.csrf = Some(session.csrf_token().await.map_err(|_| Error::Unavailable)?);
    }
    page.running = history::running(&console.pool, &world)
        .await?
        .map(|(owner, done, all)| (owner == actor.account, done, all));
    page.items = history::price_items(&console.pool, &world).await?;
    page.item = item_type(selection.item.as_deref())?
        .map(|item| item.to_string())
        .or_else(|| page.items.first().cloned())
        .unwrap_or_default();
    // The page shows stored game data, so the view is on record before it is sent.
    record_console_view(
        &console.pool,
        actor,
        Uuid::now_v7(),
        "analytics-overview",
        json!({ "world_id": world, "selector_count": page.worlds.len(), "from": from.to_string(), "to": to.to_string() }),
    )
    .await
    .map_err(|_| Error::Unavailable)?;
    let attempts = history::latest(&console.pool, &world).await?;
    let bounds = (
        from.midnight().assume_utc(),
        to.next_day().ok_or(Error::Invalid)?.midnight().assume_utc(),
    );
    let mut cards = Vec::new();
    for form in Form::ALL {
        cards.push(card(&console.pool, &page, &world, form, bounds, now, &attempts).await?);
    }
    page.cards = cards;
    Ok(page)
}

async fn submit<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    _: Extension<oteryn_web::csrf::Verified>,
    axum::Form(form): axum::Form<RefreshForm>,
) -> Result<Response, Response> {
    authorize(&console, actor).await?;
    let language = if form.lang == "en" { "en" } else { "pl" };
    let item = item_type(form.item_type_id.as_deref()).map_err(IntoResponse::into_response)?;
    let mut query = vec![("lang", language.to_owned())];
    let progress = history::refresh(
        &console.channel,
        &console.pool,
        actor,
        &session,
        &form.world,
        item,
    )
    .await;
    match progress {
        Ok(progress) => {
            query.push(("world", form.world));
            if let Some(item) = item {
                query.push(("item", item.to_string()));
            }
            if progress == Progress::Busy {
                query.push(("notice", "busy".to_owned()));
            }
        }
        Err(Error::Unavailable) => query.push(("notice", "unavailable".to_owned())),
        Err(error) => return Err(error.into_response()),
    }
    let query =
        serde_urlencoded::to_string(query).map_err(|_| Error::Unavailable.into_response())?;
    Ok(Redirect::to(&format!("{PATH}?{query}")).into_response())
}

#[cfg(test)]
#[path = "analytics_overview_tests.rs"]
mod tests;
