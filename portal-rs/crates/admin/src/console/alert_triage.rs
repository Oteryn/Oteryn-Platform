//! Staff alert triage over the signed Game query and command stores.
use super::{
    monitoring::{Phase2Result, RECEIPT_FRESHNESS, receipt_fresh},
    *,
};
use crate::control::{
    self, Target,
    commands::{AlertSource, CommandError},
};
use oteryn_web::csrf::Verified;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const PATH: &str = "/console/monitoring/alerts";
const LIST: &str = "ops.alerts.list";
const ACK: &str = "ops.alerts.ack";

pub(super) fn routes<P: Permissions>(console: Console<P, StoredChannel>) -> Router {
    Router::new()
        .route("/console/monitoring/alerts", get(page::<P>).post(list::<P>))
        .route(
            "/console/monitoring/alerts/ack",
            axum::routing::post(ack::<P>),
        )
        .with_state(Arc::new(console))
}

pub(super) async fn link<P: Permissions>(
    permissions: &P,
    actor: CheckContext,
    lang: &str,
) -> Option<panels::Link> {
    permissions
        .check_report(actor, Permission::GameOpsRead)
        .await
        .ok()?;
    Some(panels::Link {
        url: format!("{PATH}?lang={lang}"),
        label: text(lang, "adm3-c-title"),
    })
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
        .check_report(actor, Permission::GameOpsRead)
        .await
        .map_err(IntoResponse::into_response)
}

fn scope(selector: &str) -> Result<Target, Error> {
    if selector == "global" {
        return Ok(Target::default());
    }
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

fn selector(target: &Target) -> String {
    if let Some(id) = &target.node_id {
        format!("node:{id}")
    } else if let Some(id) = &target.world_id {
        format!("world:{id}")
    } else {
        "global".to_owned()
    }
}

async fn authorize_ack<P: Permissions>(
    permissions: &P,
    actor: CheckContext,
    op: &control::catalog::GameOperation,
) -> Result<(), Error> {
    for grant in control::commands::required_permissions(op).map_err(|_| Error::Denied)? {
        permissions.check_report(actor, grant).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectionQuery {
    lang: Option<String>,
    request: Option<Uuid>,
    scope: Option<String>,
    #[serde(default)]
    unavailable: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListForm {
    _csrf: String,
    lang: Option<String>,
    scope: String,
    previous: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AckForm {
    _csrf: String,
    lang: Option<String>,
    request: Uuid,
    alert_id: String,
}

#[derive(Deserialize)]
struct Alert {
    alert_id: String,
    kind: String,
    opened_at: String,
    acknowledged_at: Option<String>,
    world_id: Option<String>,
    node_id: Option<String>,
}

#[derive(Deserialize)]
struct AlertList {
    alerts: Vec<Alert>,
    next_cursor: Option<String>,
}

impl AlertList {
    fn verified(value: &Value) -> Result<Self, Error> {
        if !control::result_schema::valid_success(LIST, 1, value) {
            return Err(Error::Unavailable);
        }
        serde_json::from_value(value.clone()).map_err(|_| Error::Unavailable)
    }
}

#[derive(Template)]
#[template(
    path = "admin/alert_triage.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    nav: Vec<panels::Link>,
    scopes: Vec<(String, String)>,
    csrf: String,
    request: Option<Uuid>,
    selected: String,
    feed: Feed,
    can_ack: bool,
}

impl Page {
    fn tr(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn kind(&self, kind: &str) -> String {
        self.tr(&format!("report-value-{}", kind.replace('_', "-")))
    }
}

struct Feed {
    state: &'static str,
    updated: Option<String>,
    list: Option<AlertList>,
}

impl Feed {
    fn from_result(
        result: Result<Phase2Result, Error>,
        updated: Option<String>,
        now: OffsetDateTime,
    ) -> Self {
        let mut updated = updated;
        let (state, list) = match result {
            Ok(Phase2Result::Pending) => ("pending", None),
            Ok(Phase2Result::Refused) => ("report-refused", None),
            Ok(Phase2Result::Succeeded {
                value, completed, ..
            }) if receipt_fresh(completed, now) => match AlertList::verified(&value) {
                Ok(list) => {
                    updated = completed
                        .to_offset(time::UtcOffset::UTC)
                        .format(&Rfc3339)
                        .ok();
                    ("fresh", Some(list))
                }
                Err(_) => ("report-refused", None),
            },
            _ => ("unavailable", None),
        };
        Self {
            state,
            list,
            updated,
        }
    }
}

// Receipt intake verifies and commits the success before recording it here.
async fn last_update(
    pool: &PgPool,
    actor: Uuid,
    request: Option<Uuid>,
    scope: Option<&Target>,
) -> Result<Option<String>, Error> {
    let completed: Option<String> = sqlx::query_scalar(
        "WITH selected AS (
            SELECT r.target,r.created_at FROM admin_control_requests r
            WHERE r.request_id=$3 AND r.actor=$1 AND r.operation=$2
                AND r.kind='query' AND r.operation_version=1 AND NOT r.dry_run
                AND EXISTS (SELECT 1 FROM audit_log a WHERE a.request_id=r.request_id
                    AND a.actor=r.actor AND a.action='console.query.admitted')
         )
         SELECT receipt.payload->>'completed_at'
         FROM admin_control_requests previous
         JOIN admin_control_results receipt ON receipt.request_id=previous.request_id
            AND receipt.agent_id=previous.agent_id AND receipt.status='succeeded'
            AND receipt.payload->>'completed_at' IS NOT NULL
         WHERE previous.actor=$1 AND previous.operation=$2 AND previous.status='succeeded'
            AND previous.kind='query' AND previous.operation_version=1 AND NOT previous.dry_run
            AND ($3::uuid IS NULL OR EXISTS (SELECT 1 FROM selected
                 WHERE selected.target=previous.target AND previous.created_at<=selected.created_at))
            AND ($4::jsonb IS NULL OR previous.target=$4)
            AND EXISTS (SELECT 1 FROM audit_log a WHERE a.request_id=previous.request_id
                AND a.actor=previous.actor AND a.action='console.query.admitted')
         ORDER BY receipt.received_at DESC LIMIT 1",
    )
    .bind(actor)
    .bind(LIST)
    .bind(request)
    .bind(scope.map(sqlx::types::Json))
    .fetch_optional(pool)
    .await?;
    Ok(completed
        .and_then(|stamp| OffsetDateTime::parse(&stamp, &Rfc3339).ok())
        .and_then(|stamp| stamp.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok()))
}

async fn latest_request(pool: &PgPool, actor: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT r.request_id FROM admin_control_requests r
         WHERE r.actor=$1 AND r.operation=$2 AND r.operation_version=1
            AND r.kind='query' AND NOT r.dry_run
            AND EXISTS (SELECT 1 FROM audit_log a WHERE a.request_id=r.request_id
                AND a.actor=r.actor AND a.action='console.query.admitted')
         ORDER BY r.created_at DESC, r.request_id DESC LIMIT 1",
    )
    .bind(actor)
    .bind(LIST)
    .fetch_optional(pool)
    .await
}

async fn page<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    session: Option<Extension<BrowserSession>>,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    Query(query): Query<SelectionQuery>,
) -> Result<Response, Response> {
    authorize(&console, actor).await?;
    let language = lang(
        &headers,
        chrome.as_deref(),
        &Selection {
            lang: query.lang,
            ..Selection::default()
        },
    );
    let scopes: Vec<_> = console
        .channel
        .phase2_targets(LIST)
        .await
        .unwrap_or_default()
        .iter()
        .map(|target| {
            let key = selector(target);
            let label = if key == "global" {
                text(language, "report-global-alerts")
            } else {
                key.clone()
            };
            (key, label)
        })
        .collect();
    record_console_inventory(&console.pool, actor, "adm3-c-alert-scopes", scopes.len())
        .await
        .map_err(IntoResponse::into_response)?;
    let scope = query
        .scope
        .as_deref()
        .map(scope)
        .transpose()
        .map_err(IntoResponse::into_response)?;
    let mut selected = scope.as_ref().map(selector).unwrap_or_default();
    let mut can_ack = false;
    let enabled = console.channel.phase2_enabled(LIST);
    let request = match query.request {
        None if enabled && !query.unavailable && scope.is_none() => {
            latest_request(&console.pool, actor.account)
                .await
                .ok()
                .flatten()
        }
        request => request,
    };
    let updated = last_update(&console.pool, actor.account, request, scope.as_ref())
        .await
        .ok()
        .flatten();
    let mut result = Err(Error::Unavailable);
    if let Some(request) = request.filter(|_| enabled && !query.unavailable) {
        result = console
            .channel
            .phase2_result(actor.account, LIST, request)
            .await;
        if let Ok(Phase2Result::Succeeded {
            target,
            owner,
            completed,
            ..
        }) = &result
            && scope.as_ref().is_none_or(|scope| scope == target)
            && receipt_fresh(*completed, OffsetDateTime::now_utc())
        {
            selected = selector(target);
            let command = console.channel.commands(console.enabled);
            if let Ok(op) = command.operation(ACK)
                && authorize_ack(&console.permissions, actor, op).await.is_ok()
                && let Ok(agents) = command.store.current_channel_agents(&console.pool).await
            {
                can_ack = command.alert_owner_available(op, &agents, target, owner);
            }
            record_console_view(&console.pool, actor, request, "alert-triage", json!(target))
                .await
                .map_err(|_| Error::Unavailable.into_response())?;
        } else if matches!(&result, Ok(Phase2Result::Succeeded { target, .. }) if scope.as_ref().is_some_and(|scope| scope != target))
        {
            result = Err(Error::Unavailable);
        }
    }
    let feed = Feed::from_result(result, updated, OffsetDateTime::now_utc());
    let csrf = if scopes.is_empty() {
        String::new()
    } else {
        let Extension(session) = session.ok_or_else(|| Error::Denied.into_response())?;
        commands::csrf(&session)
            .await
            .map_err(IntoResponse::into_response)?
    };
    Ok(oteryn_web::render(&Page {
        lang: language,
        nav: navigation(&console.permissions, actor, language).await,
        scopes,
        csrf,
        request,
        selected,
        feed,
        can_ack,
    }))
}

fn continuation(
    target: &Target,
    result: Phase2Result,
    now: OffsetDateTime,
) -> Result<Value, Error> {
    let Phase2Result::Succeeded {
        target: previous,
        mut params,
        value,
        completed,
        ..
    } = result
    else {
        return Err(Error::Unavailable);
    };
    if *target != previous {
        return Err(Error::Invalid);
    }
    if !receipt_fresh(completed, now) {
        return Err(Error::Unavailable);
    }
    let cursor = AlertList::verified(&value)?
        .next_cursor
        .ok_or(Error::Invalid)?;
    params["cursor"] = json!(cursor);
    Ok(params)
}

fn form_lang(lang: Option<&str>) -> &'static str {
    if lang == Some("en") { "en" } else { "pl" }
}

fn unavailable_redirect(
    language: &str,
    request: Option<Uuid>,
    scope: Option<&str>,
) -> Result<Response, Response> {
    let mut query = vec![
        ("lang", language.to_owned()),
        ("unavailable", "true".into()),
    ];
    if let Some(id) = request {
        query.push(("request", id.to_string()));
    }
    if let Some(scope) = scope {
        query.push(("scope", scope.to_owned()));
    }
    let query = serde_urlencoded::to_string(query).map_err(|_| Error::Invalid.into_response())?;
    Ok(Redirect::to(&format!("{PATH}?{query}")).into_response())
}

async fn list<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Extension(_csrf): Extension<Verified>,
    Form(form): Form<ListForm>,
) -> Result<Response, Response> {
    authorize(&console, actor).await?;
    let target = scope(&form.scope).map_err(IntoResponse::into_response)?;
    let language = form_lang(form.lang.as_deref());
    let unavailable = || unavailable_redirect(language, form.previous, Some(&form.scope));
    let params = if let Some(previous) = form.previous {
        match console
            .channel
            .phase2_result(actor.account, LIST, previous)
            .await
            .and_then(|receipt| continuation(&target, receipt, OffsetDateTime::now_utc()))
        {
            Ok(params) => params,
            Err(Error::Unavailable) => return unavailable(),
            Err(error) => return Err(error.into_response()),
        }
    } else {
        json!({"limit": 25})
    };
    match console
        .channel
        .submit_phase2(actor, &session, LIST, target, params)
        .await
    {
        Ok(request) => {
            Ok(Redirect::to(&format!("{PATH}?lang={language}&request={request}")).into_response())
        }
        Err(Error::Unavailable) => unavailable(),
        Err(error) => Err(error.into_response()),
    }
}

fn ack_target(
    request: Uuid,
    result: Phase2Result,
    alert_id: &str,
    now: OffsetDateTime,
) -> Result<(Target, AlertSource), Error> {
    let Phase2Result::Succeeded {
        owner,
        target,
        value,
        completed,
        ..
    } = result
    else {
        return Err(Error::Unavailable);
    };
    if !receipt_fresh(completed, now) {
        return Err(Error::Unavailable);
    }
    let list = AlertList::verified(&value)?;
    if !list
        .alerts
        .iter()
        .any(|alert| alert.alert_id == alert_id && alert.acknowledged_at.is_none())
    {
        return Err(Error::Invalid);
    }
    Ok((
        target,
        AlertSource {
            request,
            owner: *owner,
            expires_at: completed + RECEIPT_FRESHNESS,
        },
    ))
}

async fn ack<P: Permissions>(
    State(console): State<Arc<Console<P, StoredChannel>>>,
    Extension(actor): Extension<CheckContext>,
    csrf: Option<Extension<Verified>>,
    Form(form): Form<AckForm>,
) -> Result<Response, Response> {
    authorize(&console, actor).await?;
    let command = console.channel.commands(console.enabled);
    let op = control::commands::definitions()
        .find(|op| op.name == ACK)
        .ok_or_else(|| Error::Unavailable.into_response())?;
    let csrf_valid = csrf
        .zip(actor.session_proof)
        .is_some_and(|(proof, session)| proof.matches_session(&session.session_hash));
    if !csrf_valid {
        return Err(Error::Denied.into_response());
    }
    authorize_ack(&console.permissions, actor, op)
        .await
        .map_err(IntoResponse::into_response)?;
    let language = form_lang(form.lang.as_deref());
    let unavailable = || unavailable_redirect(language, Some(form.request), None);
    let (target, source) = match console
        .channel
        .phase2_result(actor.account, LIST, form.request)
        .await
        .and_then(|result| {
            ack_target(
                form.request,
                result,
                &form.alert_id,
                OffsetDateTime::now_utc(),
            )
        }) {
        Ok(evidence) => evidence,
        Err(Error::Unavailable) => return unavailable(),
        Err(error) => return Err(error.into_response()),
    };
    match command
        .preview_alert(actor, target, &form.alert_id, source)
        .await
    {
        Ok(id) => Ok(commands::receipt_redirect(id, language)),
        Err(
            CommandError::Unavailable(_)
            | CommandError::Expired
            | CommandError::Store(control::Error::Disabled | control::Error::Unavailable),
        ) => unavailable(),
        Err(error) => Ok(commands::preview_error(language, &error)),
    }
}

#[cfg(test)]
#[path = "alert_triage_tests.rs"]
mod tests;
