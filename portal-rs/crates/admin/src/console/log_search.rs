//! Scoped tails over the signed phase-2 query channel.
use super::{
    monitoring::{Phase2Result, receipt_fresh, receipt_remaining_ms},
    *,
};
use crate::control::{self, Target};
use axum::extract::DefaultBodyLimit;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const PATH: &str = "/console/monitoring/logs";
const SCRIPT: &str = include_str!("../../../../templates/admin/log_search.js");
const OPERATION: &str = "ops.logs.tail";
const COLUMNS: &[&str] = &[
    "ts", "level", "process", "module", "event", "code", "world", "channel", "build", "wire",
];

pub(super) async fn link<P: Permissions>(
    permissions: &P,
    actor: CheckContext,
    language: &str,
) -> Option<panels::Link> {
    permissions
        .check_report(actor, Permission::GameOpsLogsRead)
        .await
        .ok()?;
    Some(panels::Link {
        label: text(language, "adm3-b-title"),
        url: format!("{PATH}?lang={language}"),
    })
}

pub(super) fn routes<P: Permissions>(console: Console<P, StoredChannel>) -> Router {
    Router::new()
        .route(PATH, get(page::<P>).post(submit::<P>))
        .route("/console/monitoring/logs.js", get(script::<P>))
        .layer(DefaultBodyLimit::max(4096))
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
        .check_report(actor, Permission::GameOpsLogsRead)
        .await
        .map_err(IntoResponse::into_response)
}

async fn script<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
) -> Result<impl IntoResponse, Response> {
    authorize(&console, actor).await?;
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/javascript; charset=utf-8",
        )],
        SCRIPT,
    ))
}

fn target(selector: &str) -> Result<Target, Error> {
    let (kind, id) = selector.split_once(':').ok_or(Error::Invalid)?;
    if id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        return Err(Error::Invalid);
    }
    match kind {
        "world" => Ok(Target {
            world_id: Some(id.into()),
            ..Target::default()
        }),
        "node" => Ok(Target {
            node_id: Some(id.into()),
            ..Target::default()
        }),
        _ => Err(Error::Invalid),
    }
}

fn scoped(target: &Target) -> Option<(&'static str, &str)> {
    match (
        &target.world_id,
        &target.node_id,
        &target.account_ref,
        &target.character_id,
    ) {
        (Some(id), None, None, None) => Some(("world", id)),
        (None, Some(id), None, None) => Some(("node", id)),
        _ => None,
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TailSelection {
    lang: Option<String>,
    target: Option<String>,
    request: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TailForm {
    _csrf: String,
    lang: String,
    target: String,
}

fn tail_params(now: OffsetDateTime) -> Result<Value, Error> {
    let to = now.replace_nanosecond(0).map_err(|_| Error::Invalid)?;
    let from = to - time::Duration::hours(1);
    Ok(json!({
        "limit": 100,
        "from": from.format(&Rfc3339).map_err(|_| Error::Invalid)?,
        "to": to.format(&Rfc3339).map_err(|_| Error::Invalid)?,
    }))
}

fn tail_url(language: &str, selector: &str, request: Option<Uuid>) -> Result<String, Error> {
    let mut query = vec![("lang", language.into()), ("target", selector.to_owned())];
    if let Some(id) = request {
        query.push(("request", id.to_string()));
    }
    let query = serde_urlencoded::to_string(query).map_err(|_| Error::Invalid)?;
    Ok(format!("{PATH}?{query}"))
}

async fn submit<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    session: Option<Extension<BrowserSession>>,
    csrf: Option<Extension<oteryn_web::csrf::Verified>>,
    Form(form): Form<TailForm>,
) -> Result<Response, Response> {
    authorize(&console, actor).await?;
    let (Some(Extension(session)), Some(_)) = (session, csrf) else {
        return Err(Error::Denied.into_response());
    };
    let language = if form.lang == "en" { "en" } else { "pl" };
    let scope = target(&form.target).map_err(IntoResponse::into_response)?;
    let params = tail_params(OffsetDateTime::now_utc()).map_err(IntoResponse::into_response)?;
    let request = match console
        .channel
        .submit_phase2(actor, &session, OPERATION, scope, params)
        .await
    {
        Ok(id) => Some(id),
        Err(Error::Unavailable) => None,
        Err(error) => return Err(error.into_response()),
    };
    let url = tail_url(language, &form.target, request).map_err(IntoResponse::into_response)?;
    Ok(Redirect::to(&url).into_response())
}

#[derive(Template)]
#[template(
    path = "admin/log_search.html",
    config = "src/console/templates/askama.toml"
)]
struct LogPage {
    lang: &'static str,
    nav: Vec<panels::Link>,
    targets: Vec<(String, String)>,
    selected: String,
    csrf: String,
    poll: Option<String>,
    state: &'static str,
    last_update: Option<String>,
    rows: Option<Vec<Vec<String>>>,
    remaining_ms: Option<i64>,
}

impl LogPage {
    fn tr(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn show_result(
        &mut self,
        result: Result<VerifiedTail, &'static str>,
        last: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) {
        self.remaining_ms = None;
        let last = match result {
            Ok(tail) => {
                self.remaining_ms = receipt_remaining_ms(tail.completed, now);
                self.rows = tail.rows.filter(|_| self.remaining_ms.is_some());
                if self.rows.is_some() {
                    self.state = "fresh";
                    Some(tail.completed)
                } else {
                    self.state = "unavailable";
                    last.max(Some(tail.completed))
                }
            }
            Err(state) => {
                self.state = state;
                self.rows = None;
                last
            }
        };
        self.last_update =
            last.and_then(|at| at.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok());
    }

    fn has_selected_target(&self) -> bool {
        self.targets
            .iter()
            .any(|(value, _)| value == &self.selected)
    }

    fn columns(&self) -> impl Iterator<Item = String> {
        COLUMNS
            .iter()
            .map(|field| self.tr(&format!("report-field-{field}")))
    }
}

struct VerifiedTail {
    completed: OffsetDateTime,
    rows: Option<Vec<Vec<String>>>,
}

fn verified_tail(
    result: Phase2Result,
    scope: &Target,
    now: OffsetDateTime,
) -> Result<VerifiedTail, &'static str> {
    let (actual, value, completed) = match result {
        Phase2Result::Succeeded {
            target,
            value,
            completed,
            ..
        } => (target, value, completed),
        Phase2Result::Pending => return Err("pending"),
        Phase2Result::Unavailable | Phase2Result::Refused => return Err("unavailable"),
    };
    if &actual != scope
        || scoped(scope).is_none()
        || completed > now
        || !control::result_schema::valid_success(OPERATION, 1, &value)
    {
        return Err("unavailable");
    }
    let rows = receipt_fresh(completed, now).then(|| {
        value["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|line| {
                COLUMNS
                    .iter()
                    .map(|field| match &line[*field] {
                        Value::String(value) => value.clone(),
                        Value::Number(value) => value.to_string(),
                        _ => "—".into(),
                    })
                    .collect()
            })
            .collect()
    });
    Ok(VerifiedTail { completed, rows })
}

// Read timestamp and scope from the audit of a previously verified receipt.
async fn last_verified(
    pool: &PgPool,
    actor: Uuid,
    scope: Option<&Target>,
) -> Result<Option<(sqlx::types::Json<Target>, OffsetDateTime)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT after->'scope', (after->>'completed_at')::timestamptz AS completed
         FROM audit_log
         WHERE actor=$1 AND action='console.viewed' AND target=$2
           AND ($3::jsonb IS NULL OR after->'scope'=$3)
         ORDER BY completed DESC NULLS LAST LIMIT 1",
    )
    .bind(actor)
    .bind(OPERATION)
    .bind(scope.map(sqlx::types::Json))
    .fetch_optional(pool)
    .await
}

async fn scoped_result(
    channel: &StoredChannel,
    actor: Uuid,
    scope: &Target,
    request_id: Uuid,
) -> Phase2Result {
    if !matches!(
        channel.store.get(request_id).await,
        Ok(Some(request))
            if request.actor == actor && request.operation == OPERATION && &request.target.0 == scope
    ) {
        return Phase2Result::Unavailable;
    }
    channel
        .phase2_result(actor, OPERATION, request_id)
        .await
        .unwrap_or(Phase2Result::Unavailable)
}

async fn page<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    session: Option<Extension<BrowserSession>>,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    Query(selection): Query<TailSelection>,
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
    let mut view = LogPage {
        lang: language,
        nav: navigation(&console.permissions, actor, language).await,
        targets: vec![],
        selected: selection.target.clone().unwrap_or_default(),
        csrf: String::new(),
        poll: None,
        state: "unavailable",
        last_update: None,
        rows: None,
        remaining_ms: None,
    };
    let enabled = console.channel.phase2_enabled(OPERATION);
    if enabled && let Ok(targets) = console.channel.phase2_targets(OPERATION).await {
        view.targets = targets
            .iter()
            .filter_map(|target| {
                let (kind, id) = scoped(target)?;
                Some((
                    format!("{kind}:{id}"),
                    format!("{} · {id}", text(language, &format!("report-{kind}"))),
                ))
            })
            .collect();
        view.targets.sort_unstable();
        view.targets.dedup();
        record_console_inventory(
            &console.pool,
            actor,
            "adm3-b-log-targets",
            view.targets.len(),
        )
        .await
        .map_err(IntoResponse::into_response)?;
        if !view.targets.is_empty()
            && let Some(Extension(session)) = session
        {
            view.csrf = session
                .csrf_token()
                .await
                .map_err(|_| Error::Unavailable.into_response())?;
        }
    }
    let scope = selection
        .target
        .as_deref()
        .map(target)
        .transpose()
        .map_err(IntoResponse::into_response)?;
    let previous = last_verified(&console.pool, actor.account, scope.as_ref())
        .await
        .ok()
        .flatten();
    if let Some(scope) = scope {
        let last = previous.map(|(_, completed)| completed);
        let mut result = Err("unavailable");
        if enabled && let Some(id) = selection.request.filter(|id| id.get_version_num() == 7) {
            let receipt = scoped_result(&console.channel, actor.account, &scope, id).await;
            result = verified_tail(receipt, &scope, OffsetDateTime::now_utc());
            if let Ok(tail) = &result {
                let stamp = tail
                    .completed
                    .format(&Rfc3339)
                    .map_err(|_| Error::Unavailable.into_response())?;
                record_console_view(
                    &console.pool,
                    actor,
                    id,
                    OPERATION,
                    json!({
                        "scope": scope, "completed_at": stamp,
                    }),
                )
                .await
                .map_err(|_| Error::Unavailable.into_response())?;
            }
            view.poll = Some(
                tail_url(language, &view.selected, Some(id))
                    .map_err(IntoResponse::into_response)?,
            );
        }
        view.show_result(result, last, OffsetDateTime::now_utc());
    } else if let Some((sqlx::types::Json(scope), completed)) = previous
        && let Some((kind, id)) = scoped(&scope)
    {
        view.selected = format!("{kind}:{id}");
        view.show_result(
            Err("unavailable"),
            Some(completed),
            OffsetDateTime::now_utc(),
        );
    }
    Ok(oteryn_web::render(&view))
}

#[cfg(test)]
#[path = "log_search_tests.rs"]
mod tests;
