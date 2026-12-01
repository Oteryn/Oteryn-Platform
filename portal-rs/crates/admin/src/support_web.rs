//! Guarded SSR support routes composed with an authoritative support domain adapter.
use super::*;
use crate::console::enforcement::{Language as GameLanguage, StateLabel};
use crate::control::controls::{Refusal, http::enforcement_step_up};
use crate::rbac::GamePermissionFlags;
use crate::web::{self, PanelConfig, StaffSession};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{
        DefaultBodyLimit, FromRequest, Path, Query, Request, State,
        rejection::{FormRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_identity::mfa::Mfa;
use oteryn_web::session::{BrowserSession, SessionMutationDeadline, with_post_deadline};
use std::sync::Arc;

struct Panel<A, B> {
    pool: PgPool,
    auth: Authorizer<A>,
    backend: B,
    game_enforcement: bool,
    appeal_mfa: Option<Mfa>,
}
impl<A, B: Backend> Panel<A, B> {
    fn game_profiles(&self) -> &[GameSanctionProfile] {
        if self.game_enforcement
            && let Some(issuer) = self.backend.game_sanction_issuer()
        {
            return issuer.profiles();
        }
        &[]
    }
}
pub(crate) const REPORTS_PATH: &str = "/admin/moderation/reports";
const MAX_PAGE: u32 = 10000;
const CREATE_PATH: &str = "/admin/moderation/enforcement/create";
pub const GAME_SANCTION_FORM_PATH: &str = "/admin/moderation/enforcement/create#game-sanction";

pub fn game_sanction_confirmation_path(lang: &str) -> String {
    format!("/{lang}/admin/moderation/enforcement/confirm")
}

const APPEAL_STEP_UP: &str = "/appeal-step-up";
const APPEALS_PATH: &str = "/admin/moderation/enforcement/appeals";
const CHARACTER_ENFORCEMENT_FLAG: &str = "PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED";

#[derive(Clone, Copy)]
struct AreaConfig {
    area: Area,
    character_enabled: bool,
}

#[derive(Default)]
struct RecordView {
    create: bool,
    character_cases: bool,
    character_enabled: bool,
    can_verify: bool,
    can_link: bool,
    can_accept_appeal: bool,
    appeal_step_up: bool,
    character: Option<CharacterEnforcement>,
}

#[derive(Deserialize, Default)]
struct Paging {
    page: Option<u32>,
}
#[derive(Deserialize, Default)]
struct MessagePaging {
    after: Option<Uuid>,
}
#[derive(Deserialize)]
struct Input {
    lock_version: i64,
    reason: Option<String>,
    #[serde(rename = "_csrf", default)]
    _csrf: Option<String>,
    #[serde(flatten)]
    command: Command,
}

impl Input {
    fn reason(&self) -> Result<Option<&str>, Error> {
        match self.reason.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(reason) if reason.chars().count() >= 8 && super::text(reason, 500, false) => {
                Ok(Some(reason))
            }
            _ => Err(Error::Invalid),
        }
    }
}

pub fn configured_router<B: Backend>(
    pool: PgPool,
    backend: B,
) -> Result<Router, Box<dyn std::error::Error>> {
    configured_router_from(pool, backend, &|key| std::env::var(key).ok())
}
/// [`configured_router`] reading its configuration through `lookup`.
pub fn configured_router_from<B: Backend>(
    pool: PgPool,
    backend: B,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let mut routes = Router::new();
    let game_enforcement = lookup("PORTAL_GAME_ENFORCEMENT_ENABLED").as_deref() == Some("true");
    let character_enabled = lookup(CHARACTER_ENFORCEMENT_FLAG).as_deref() == Some("true");
    for area in [Area::Tickets, Area::Reports, Area::Enforcement] {
        // Fence disabled surfaces before staff authorization and form extraction.
        let flag = match area {
            Area::Tickets => Some("OTERYN_SUPPORT_TICKETS"),
            Area::Reports | Area::Enforcement => None,
        };
        if flag.is_some_and(|flag| lookup(flag).as_deref() != Some("true")) {
            continue;
        }
        let state = Arc::new(Panel {
            pool: pool.clone(),
            auth: Authorizer::new(
                pool.clone(),
                web::PortalIdentity::configured_from(pool.clone(), lookup),
            )
            .with_game_flags(GamePermissionFlags {
                enabled: game_enforcement,
                deploy: false,
            }),
            backend: backend.clone(),
            game_enforcement,
            appeal_mfa: (area == Area::Enforcement && game_enforcement)
                .then(|| Mfa::configured_from(pool.clone(), lookup).ok())
                .flatten(),
        });
        routes = routes.merge(web::configured_guard_any_from(
            area_routes(area, state, character_enabled),
            pool.clone(),
            area.permissions(),
            lookup,
        )?);
    }
    Ok(routes)
}
/// All routes use the same mandatory host/session/CSRF/MFA and exact permission guard.
pub fn router<I: StaffSession, A: AccountStateReader + Clone + 'static, B: Backend>(
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
    backend: B,
) -> Router {
    let mut routes = Router::new();
    for area in [Area::Tickets, Area::Reports, Area::Enforcement] {
        let state = Arc::new(Panel {
            pool: pool.clone(),
            auth: Authorizer::new(pool.clone(), accounts.clone()).with_game_flags(
                GamePermissionFlags {
                    enabled: true,
                    deploy: false,
                },
            ),
            backend: backend.clone(),
            // The injected issuer supplies the configured profiles for this constructor.
            game_enforcement: true,
            appeal_mfa: (area == Area::Enforcement)
                .then(|| Mfa::configured(pool.clone()).ok())
                .flatten(),
        });
        routes = routes.merge(web::guarded_any(
            area_routes(area, state, false),
            pool.clone(),
            config.clone(),
            identity.clone(),
            accounts.clone(),
            area.permissions(),
        ));
    }
    routes
}
fn base(area: Area) -> &'static str {
    match area {
        Area::Tickets => "/admin/support/tickets",
        Area::Reports => REPORTS_PATH,
        Area::Enforcement => "/admin/moderation/enforcement",
    }
}

/// Apply outside shared chrome to cover enforcement submissions from their first session read.
pub fn with_browser_deadline(app: Router) -> Router {
    with_post_deadline(app, |path| {
        path.strip_prefix(base(Area::Enforcement))
            .and_then(|tail| tail.strip_prefix('/'))
            .is_some_and(|tail| {
                let id = tail.strip_suffix(APPEAL_STEP_UP).unwrap_or(tail);
                !id.is_empty() && !id.contains('/')
            })
    })
}

fn area_routes<A: AccountStateReader + 'static, B: Backend>(
    area: Area,
    state: Arc<Panel<A, B>>,
    character_enabled: bool,
) -> Router {
    let routes = Router::new();
    let routes = if area == Area::Enforcement {
        routes
            .route(CREATE_PATH, get(create_page::<A, B>))
            .route(APPEALS_PATH, get(appeal_queue::<A, B>))
    } else {
        routes
    };
    let routes = if area == Area::Enforcement && state.appeal_mfa.is_some() {
        routes.route(
            &format!("{}/{{id}}{APPEAL_STEP_UP}", base(area)),
            post(appeal_step_up::<A, B>).layer(DefaultBodyLimit::max(4096)),
        )
    } else {
        routes
    };
    let routes = if area == Area::Tickets {
        routes.route(base(area), get(ticket_queue::<A, B>))
    } else {
        routes.route(base(area), get(list::<A, B>))
    };
    routes
        .route(
            &format!("{}/{{id}}", base(area)),
            get(show::<A, B>).post(change::<A, B>),
        )
        .layer(Extension(area))
        .layer(Extension(AreaConfig {
            area,
            character_enabled,
        }))
        .with_state(state)
}
fn valid_record(area: Area, record: &Record) -> bool {
    !record.id.is_nil()
        && record.version > 0
        && record.appeal_status.as_deref().is_none_or(|status| {
            area == Area::Enforcement
                && matches!(status, "requested" | "reviewing" | "accepted" | "rejected")
        })
        && match area {
            Area::Tickets => ticket_status(&record.status),
            Area::Reports => matches!(
                record.status.as_str(),
                "submitted" | "reviewing" | "actioned" | "rejected" | "closed"
            ),
            Area::Enforcement => matches!(
                record.status.as_str(),
                "pending" | "active" | "expired" | "revoked"
            ),
        }
}
fn status(error: Error, lang: &str) -> Response {
    let code = match error {
        Error::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        Error::Denied => StatusCode::FORBIDDEN,
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Conflict | Error::StaleTicketVersion | Error::TicketStateConflict => {
            StatusCode::CONFLICT
        }
    };
    let key = match error {
        Error::Unavailable => "error-unavailable",
        Error::Denied => "error-denied",
        Error::NotFound => "error-not-found",
        Error::Invalid => "error-invalid",
        Error::Conflict | Error::StaleTicketVersion | Error::TicketStateConflict => {
            "error-conflict"
        }
    };
    (code, text(lang, key)).into_response()
}
fn invalid_mutation(headers: &HeaderMap) -> Response {
    let language = if language(headers) == "en" {
        oteryn_web::Language::En
    } else {
        oteryn_web::Language::Pl
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        language.text("error-422-description"),
    )
        .into_response()
}

fn language(headers: &HeaderMap) -> &'static str {
    if headers
        .get("accept-language")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("en"))
    {
        "en"
    } else {
        "pl"
    }
}
pub(crate) fn text(lang: &str, key: &str) -> String {
    let Ok(locale) = lang.parse::<unic_langid::LanguageIdentifier>() else {
        return String::new();
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![locale]);
    let source = if lang == "en" {
        include_str!("support_en.ftl")
    } else {
        include_str!("support_pl.ftl")
    };
    let Ok(resource) = fluent_bundle::FluentResource::try_new(source.to_owned()) else {
        return String::new();
    };
    if bundle.add_resource(resource).is_err() {
        return String::new();
    }
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
        .unwrap_or_default()
}
async fn list<A: AccountStateReader, B: Backend>(
    State(s): State<Arc<Panel<A, B>>>,
    Extension(area): Extension<Area>,
    Query(paging): Query<Paging>,
    headers: HeaderMap,
) -> Response {
    queue(
        &s.backend,
        area,
        paging,
        TicketFilter::default(),
        language(&headers),
        !s.game_profiles().is_empty(),
    )
    .await
}
async fn ticket_queue<A: AccountStateReader, B: Backend>(
    State(s): State<Arc<Panel<A, B>>>,
    paging: Result<Query<Paging>, QueryRejection>,
    filter: Result<Query<TicketFilter>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let lang = language(&headers);
    let (Ok(Query(paging)), Ok(Query(filter))) = (paging, filter) else {
        return QueuePage {
            lang,
            title: text(lang, "title"),
            error: Some(text(lang, "error-queue-query")),
            queue: None,
        }
        .response(StatusCode::BAD_REQUEST);
    };
    queue(&s.backend, Area::Tickets, paging, filter, lang, false).await
}

#[derive(Template)]
#[template(path = "support_queue.html")]
struct QueuePage<'a> {
    lang: &'a str,
    title: String,
    error: Option<String>,
    queue: Option<Queue>,
}

impl QueuePage<'_> {
    fn response(&self, status: StatusCode) -> Response {
        match self.render() {
            Ok(html) => (status, axum::response::Html(html)).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

struct Queue {
    heading: String,
    base: &'static str,
    filters: Option<QueueFilters>,
    all: String,
    filter: String,
    previous: Option<String>,
    previous_label: String,
    next: Option<String>,
    next_label: String,
    enforcement: bool,
    create: String,
    rows: Vec<QueueRow>,
}

struct QueueRow {
    id: Uuid,
    title: String,
    status: String,
}

struct QueueFilter {
    label: String,
    choices: Vec<QueueChoice>,
}

struct QueueFilters {
    status: QueueFilter,
    category: QueueFilter,
}

struct QueueChoice {
    value: &'static str,
    label: String,
    selected: bool,
}

async fn queue<B: Backend>(
    backend: &B,
    area: Area,
    paging: Paging,
    filter: TicketFilter,
    lang: &str,
    game_issuance: bool,
) -> Response {
    let page = paging.page.unwrap_or(1);
    if page == 0 || page > MAX_PAGE || !filter.valid() {
        return status(Error::Invalid, lang);
    }
    let records = match backend.list_filtered(area, page, &filter).await {
        Ok(v) => v,
        Err(e) => return status(e, lang),
    };
    if records.len() > 30 || records.iter().any(|record| !valid_record(area, record)) {
        return status(Error::Unavailable, lang);
    }
    let has_next = if records.len() == 30 && page < MAX_PAGE {
        match backend.list_filtered(area, page + 1, &filter).await {
            Ok(rows) => !rows.is_empty(),
            Err(e) => return status(e, lang),
        }
    } else {
        false
    };
    let mut body = format!(
        "<p><a href=\"/admin\">{}</a></p><h2>{}</h2><ul>",
        text(lang, "administration"),
        text(lang, area_key(area))
    );
    if area == Area::Enforcement {
        body.push_str(&format!(
            "<li><a href=\"{CREATE_PATH}\">{}</a></li>",
            text(lang, "create"),
        ));
        if game_issuance {
            body.push_str(&format!(
                "<li><a href=\"{GAME_SANCTION_FORM_PATH}\">{}</a></li>",
                text(lang, "issue_game_sanction"),
            ));
        }
        body.push_str(&format!(
            "<li><a href=\"{APPEALS_PATH}\">{}</a></li>",
            text(lang, "appeal_queue"),
        ));
    }
    for record in records {
        body.push_str(&format!(
            "<li><a href=\"{}/{}\">{}</a>",
            base(area),
            record.id,
            escape(&record.title)
        ));
        if let Some(status) = record.appeal_status {
            body.push_str(&format!(" · {}", text(lang, &format!("appeal-{status}"))));
        }
        if area == Area::Enforcement {
            body.push_str(&format!(" <span>({})</span>", text(lang, &record.status)));
        }
        body.push_str("</li>");
    }
    body.push_str("</ul>");
    if has_next {
        body.push_str(&format!(
            "<a href=\"{}?page={}\">{}</a>",
            base(area),
            page + 1,
            text(lang, "next")
        ));
    }
    shell(lang, body)
}

#[derive(sqlx::FromRow)]
struct QueueAppeal {
    id: Uuid,
    title: String,
    status: String,
}

#[derive(Template)]
#[template(
    ext = "html",
    source = r#"
<nav><a href="{{ enforcement_path }}">{{ self.t("enforcement") }}</a></nav>
<h2>{{ self.t("appeal_queue") }}</h2>
{% if rows.is_empty() %}
<p>{{ self.t("appeal_queue_empty") }}</p>
{% else %}
<ul>
{% for row in rows %}
    <li><a href="{{ enforcement_path }}/{{ row.id }}">{{ row.title }}</a> · {{ self.status(row.status.as_str()) }}</li>
{% endfor %}
</ul>
{% endif %}
{% if let Some(next) = next %}
<a href="{{ path }}?page={{ next }}">{{ self.t("next") }}</a>
{% endif %}
"#
)]
struct AppealsPage<'a> {
    lang: &'a str,
    path: &'static str,
    enforcement_path: &'static str,
    rows: &'a [QueueAppeal],
    next: Option<u32>,
}

impl AppealsPage<'_> {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn status(&self, appeal: &str) -> String {
        self.t(&format!("appeal-{appeal}"))
    }
}

async fn appeal_queue<A: AccountStateReader, B: Backend>(
    State(s): State<Arc<Panel<A, B>>>,
    Query(paging): Query<Paging>,
    headers: HeaderMap,
) -> Response {
    let lang = language(&headers);
    const PAGE_SIZE: usize = 30;
    let page = paging.page.unwrap_or(1);
    if !(1..=MAX_PAGE).contains(&page) {
        return status(Error::Invalid, lang);
    }
    let rows = sqlx::query_as::<_, QueueAppeal>(
        "SELECT a.sanction_id AS id, s.public_reason AS title, a.status
         FROM support_appeal_workflows a
         JOIN sanctions s ON s.id=a.sanction_id AND s.account_id=a.owner_id
         WHERE a.status IN ('requested','reviewing') AND s.status<>'pending'
         ORDER BY a.created_at DESC, a.sanction_id DESC
         LIMIT $1 OFFSET $2",
    )
    .bind((PAGE_SIZE + 1) as i64)
    .bind(i64::from(page - 1) * PAGE_SIZE as i64)
    .fetch_all(&s.pool)
    .await;
    let Ok(rows) = rows else {
        return status(Error::Unavailable, lang);
    };
    let page = AppealsPage {
        lang,
        path: APPEALS_PATH,
        enforcement_path: base(Area::Enforcement),
        rows: &rows[..rows.len().min(PAGE_SIZE)],
        next: (rows.len() > PAGE_SIZE && page < MAX_PAGE).then_some(page + 1),
    };
    match page.render() {
        Ok(body) => shell(lang, body),
        Err(_) => status(Error::Unavailable, lang),
    }
}

fn open_appeal(record: &Record) -> bool {
    record.status != "pending"
        && matches!(
            record.appeal_status.as_deref(),
            Some("requested" | "reviewing")
        )
}

async fn game_appeal_authorized<A: AccountStateReader, B: Backend>(
    panel: &Panel<A, B>,
    context: CheckContext,
) -> Result<(), Error> {
    for permission in [
        Permission::GameSanctionRead,
        Permission::GameSanctionEnforce,
    ] {
        panel
            .auth
            .check(context, permission)
            .await
            .map_err(authorization_error)?;
    }
    Ok(())
}

fn appeal_detail(id: Uuid) -> String {
    format!("{}/{id}", base(Area::Enforcement))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppealStepUp {
    _csrf: String,
    code: String,
}

fn appeal_step_up_form(lang: &str, id: Uuid, csrf: &str) -> String {
    let path = appeal_detail(id);
    format!(
        r#"<form class="op-stack" method="post" action="{path}{APPEAL_STEP_UP}">
        <input type="hidden" name="_csrf" value="{}">
        <p>{}</p>
        <label for="appeal-code">{}</label>
        <input class="op-input" id="appeal-code" name="code" inputmode="numeric" autocomplete="one-time-code" pattern="[0-9]{{6}}" required>
        <button class="op-button" type="submit">{}</button>
        </form>"#,
        escape(csrf),
        text(lang, "appeal-step-up-required"),
        text(lang, "appeal-totp-code"),
        text(lang, "appeal-confirm-totp"),
    )
}

async fn appeal_step_up<A: AccountStateReader, B: Backend>(
    State(panel): State<Arc<Panel<A, B>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    form: Result<Form<AppealStepUp>, FormRejection>,
) -> Response {
    let lang = language(&headers);
    let Some(mfa) = panel.appeal_mfa.as_ref() else {
        return status(Error::NotFound, lang);
    };
    if id.is_nil() {
        return status(Error::Invalid, lang);
    }
    if let Err(error) = game_appeal_authorized(&panel, context).await {
        return status(error, lang);
    }
    let (record, character) = match panel.backend.load_enforcement(id, None).await {
        Ok(record) => record,
        Err(error) => return status(error, lang),
    };
    if record.id != id
        || !open_appeal(&record)
        || !character.is_some_and(|character| {
            character.managed_by_console
                && panel.backend.game_appeal_profile_enabled(character.profile)
        })
    {
        return status(Error::NotFound, lang);
    }

    let confirmation = match form {
        Ok(Form(input)) => {
            enforcement_step_up::verify_with_mfa(&panel.pool, mfa.clone(), &session, &input.code)
                .await
        }
        Err(_) => Err(Refusal::InvalidInput),
    };
    let (code, message) = match confirmation {
        Ok(()) => return Redirect::to(&appeal_detail(id)).into_response(),
        Err(Refusal::Denied) => (StatusCode::FORBIDDEN, "appeal-totp-refused"),
        Err(Refusal::InvalidInput) => (StatusCode::UNPROCESSABLE_ENTITY, "error-invalid"),
        Err(Refusal::RateLimited) => (StatusCode::TOO_MANY_REQUESTS, "appeal-totp-rate-limited"),
        Err(_) => return status(Error::Unavailable, lang),
    };
    let Ok(csrf) = session.csrf_token().await else {
        return status(Error::Unavailable, lang);
    };
    (
        code,
        shell(
            lang,
            format!(
                r#"<p role="alert">{}</p>{}<p><a href="{}">{}</a></p>"#,
                text(lang, message),
                appeal_step_up_form(lang, id, &csrf),
                appeal_detail(id),
                text(lang, "appeal-back"),
            ),
        ),
    )
        .into_response()
}

async fn show<A: AccountStateReader, B: Backend>(
    State(s): State<Arc<Panel<A, B>>>,
    Extension(session): Extension<BrowserSession>,
    Extension(context): Extension<CheckContext>,
    Extension(AreaConfig {
        area,
        character_enabled,
    }): Extension<AreaConfig>,
    Path(id): Path<Uuid>,
    Query(paging): Query<MessagePaging>,
    headers: HeaderMap,
) -> Response {
    let lang = language(&headers);
    if id.is_nil() {
        return status(Error::Invalid, lang);
    }
    let loaded = if area == Area::Enforcement {
        s.backend.load_enforcement(id, paging.after).await
    } else {
        s.backend
            .load(area, id, paging.after)
            .await
            .map(|record| (record, None))
    };
    let (mut record, character) = match loaded {
        Ok(v) => v,
        Err(e) => return status(e, lang),
    };
    if record.id != id
        || !valid_record(area, &record)
        || character
            .as_ref()
            .is_some_and(|details| !uuid_v7(details.character_id) || record.enforcement.is_none())
    {
        return status(Error::Unavailable, lang);
    }
    if record.forum_post.is_some()
        && s.auth
            .check(context, Permission::ForumModerator)
            .await
            .is_err()
    {
        record.forum_post = None;
    }
    let character_cases = area == Area::Tickets
        && matches!(
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM tickets WHERE id=$1 AND category='character')",
            )
            .bind(id)
            .fetch_one(&s.pool)
            .await,
            Ok(true)
        );
    let details = match s.backend.details(area, &record).await {
        Ok(details) => details,
        Err(error) => return status(error, lang),
    };
    let can_manage_report = area == Area::Reports
        && matches!(record.status.as_str(), "submitted" | "reviewing")
        && s.auth
            .check(context, Permission::ManageSupportReports)
            .await
            .is_ok();
    let can_verify = can_manage_report && details.player_report;
    let can_link = can_manage_report
        && details.verified_target.is_some()
        && s.auth
            .check(context, Permission::ManageSupportEnforcement)
            .await
            .is_ok();
    let game_appeal = character
        .as_ref()
        .filter(|character| character.managed_by_console);
    let (can_accept_appeal, appeal_step_up) = match game_appeal {
        _ if !open_appeal(&record) => (false, false),
        None => (true, false),
        Some(character)
            if s.appeal_mfa.is_some()
                && s.backend.game_appeal_profile_enabled(character.profile) =>
        {
            match game_appeal_authorized(&s, context).await {
                Ok(()) => {
                    let Ok(mut connection) = s.pool.acquire().await else {
                        return status(Error::Unavailable, lang);
                    };
                    match enforcement_step_up::confirmed(&mut connection, &session, context.account)
                        .await
                    {
                        Ok(current) => (current, !current),
                        Err(_) => return status(Error::Unavailable, lang),
                    }
                }
                Err(Error::Denied) => (false, false),
                Err(error) => return status(error, lang),
            }
        }
        Some(_) => (false, false),
    };
    render_record(
        area,
        record,
        details,
        session,
        headers,
        RecordView {
            character_cases,
            character_enabled,
            can_verify,
            can_link,
            can_accept_appeal,
            appeal_step_up,
            character,
            ..Default::default()
        },
        &[],
    )
    .await
}
async fn create_page<A: AccountStateReader, B: Backend>(
    State(s): State<Arc<Panel<A, B>>>,
    Extension(session): Extension<BrowserSession>,
    Extension(config): Extension<AreaConfig>,
    headers: HeaderMap,
) -> Response {
    let lang = language(&headers);
    let record = Record {
        id: Uuid::now_v7(),
        version: 1,
        title: text(lang, "create"),
        status: "active".into(),
        appeal_status: None,
        messages: vec![],
        next_message: None,
        forum_post: None,
        enforcement: None,
    };
    render_record(
        Area::Enforcement,
        record,
        Details::default(),
        session,
        headers,
        RecordView {
            create: true,
            character_enabled: config.character_enabled
                && s.backend.legacy_character_creation_available(),
            ..Default::default()
        },
        s.game_profiles(),
    )
    .await
}

async fn render_record(
    area: Area,
    record: Record,
    details: Details,
    session: BrowserSession,
    headers: HeaderMap,
    view: RecordView,
    game_profiles: &[GameSanctionProfile],
) -> Response {
    let RecordView {
        create,
        character_cases,
        character_enabled,
        can_verify,
        can_link,
        can_accept_appeal,
        appeal_step_up,
        character,
    } = view;
    let lang = language(&headers);
    let csrf = match session.csrf_token().await {
        Ok(v) => v,
        Err(_) => return status(Error::Unavailable, lang),
    };
    let mut body = format!("<h2>{}</h2>", escape(&record.title));
    body.push_str(&format!(
        "<nav class=\"op-row\" aria-label=\"{}\"><a href=\"/admin\">{}</a><a href=\"{}\">{}</a></nav>",
        text(lang, "title"), text(lang, "administration"), base(area), text(lang, area_key(area)),
    ));
    if let Some(character) = &character {
        body.push_str(&format!(
            "<p>{} · <code>{}</code></p>",
            text(lang, "character_id"),
            character.character_id,
        ));
        let game_language = if lang == "en" {
            GameLanguage::En
        } else {
            GameLanguage::Pl
        };
        let requested = match &character.outcome {
            EnforcementOutcome::PlatformLocal => text(lang, "platform-local"),
            EnforcementOutcome::Pending => game_language.state(&StateLabel::Pending).to_owned(),
            EnforcementOutcome::StoredResult(receipt) => game_language
                .state(&match receipt.state {
                    EnforcementResultState::AcceptedPending => StateLabel::Pending,
                    EnforcementResultState::Applied | EnforcementResultState::Replaced => {
                        StateLabel::Applied
                    }
                    EnforcementResultState::Revoked => StateLabel::Revoked,
                    EnforcementResultState::Expired => StateLabel::Expired,
                    EnforcementResultState::Rejected => StateLabel::Refused,
                })
                .to_owned(),
        };
        body.push_str(&format!(
            "<dl><dt>{}</dt><dd data-enforcement-profile>{}</dd><dt>{}</dt><dd data-platform-decision>{}</dd><dt>{}</dt><dd data-game-request>{}</dd><dt>{}</dt><dd data-game-confirmed>{}</dd></dl><p>{}</p>",
            text(lang, "category"), character.profile.as_str(),
            text(lang, "platform-decision"), escape(&text(lang, &record.status)),
            text(lang, "game-request"), requested,
            text(lang, "game-confirmed-state"), game_language.state(&character.confirmed),
            text(lang, enforcement_outcome_key(&character.outcome)),
        ));
    } else if !create {
        body.push_str(&format!("<p>{}</p>", escape(&text(lang, &record.status))));
    }
    if let Some(details) = &record.enforcement {
        let category = character
            .as_ref()
            .map_or(details.category.as_str(), |decision| {
                decision.profile.as_str()
            });
        let expiry = details
            .expires_at
            .map_or_else(|| text(lang, "permanent"), |value| value.to_string());
        body.push_str(&format!(
            "<dl><dt>{}</dt><dd><code>{}</code></dd><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd></dl>",
            text(lang, "target"), details.target, text(lang, "category"), text(lang, category),
            text(lang, "effective_at"), details.effective_at, text(lang, "expires_at"), expiry,
        ));
    }
    if area == Area::Tickets {
        body.push_str(&format!(
            "<p><a href=\"/{lang}/admin/support/tickets/{}#screenshots\">{}</a></p>",
            record.id,
            escape(&text(lang, "screenshots")),
        ));
    }
    if character_cases {
        body.push_str(&format!(
            "<p><a href=\"/admin/character-cases?ticket={}\">{}</a></p>",
            record.id,
            escape(&web::text(lang, "character-case-title")),
        ));
    }
    if let Some(assignee) = details.assigned_to {
        body.push_str(&format!(
            "<p>{} <code>{assignee}</code></p>",
            text(lang, "assigned-to")
        ));
    }
    if let Some(target) = details.verified_target {
        body.push_str(&format!(
            "<p>{} <code>{target}</code></p>",
            text(lang, "verified-target")
        ));
    }
    if let Some(sanction) = details.linked_sanction {
        body.push_str(&format!(
            "<p>{} <code>{sanction}</code></p>",
            text(lang, "linked-sanction")
        ));
    }
    if let Some(status) = &record.appeal_status {
        body.push_str(&format!(
            "<p>{}: {}</p>",
            text(lang, "appeal_status"),
            text(lang, &format!("appeal-{status}"))
        ));
    }
    if area == Area::Reports
        && let Some(post) = record.forum_post
    {
        body.push_str(&format!(
            "<p><a href=\"/admin/forum/posts/{post}?lang={lang}\">{}</a></p>",
            text(lang, "forum-post")
        ));
    }
    for message in &record.messages {
        body.push_str(&format!(
            "<article{}><h3>{}</h3><p>{}</p></article>",
            message
                .id
                .map_or_else(String::new, |id| format!(" id=\"message-{id}\"")),
            text(
                lang,
                match (area, message.internal) {
                    (_, true) => "internal",
                    (Area::Reports, false) => "report-evidence",
                    _ => "public",
                },
            ),
            escape(&message.body)
        ));
    }
    if let Some(after) = record.next_message {
        body.push_str(&format!(
            "<a href=\"{}/{}?after={}\">{}</a>",
            base(area),
            record.id,
            after,
            text(lang, "next")
        ));
    }
    let mut actions: Vec<(&str, &[&str])> = match area {
        Area::Tickets => vec![("reply", &["body"]), ("ticket_status", &["status"])],
        Area::Reports if report_status_choices(&record.status).is_empty() => vec![],
        Area::Reports => vec![("moderate", &["status", "public_outcome", "moderator_notes"])],
        Area::Enforcement => {
            let mut actions = Vec::new();
            if character.is_none() {
                if create {
                    actions.push(("apply_sanction", APPLY_SANCTION_FIELDS));
                    actions.push(("sanction", SANCTION_FIELDS));
                } else if record.status == "pending" {
                    actions.push(("approve_sanction", &[][..]));
                } else {
                    actions.push(("sanction", SANCTION_FIELDS));
                    if record.status == "active" {
                        actions.push(("revoke_sanction", &["public_reason"][..]));
                    }
                }
            }
            if character_enabled
                && (create
                    || character
                        .as_ref()
                        .is_some_and(|state| !state.managed_by_console))
            {
                actions.push(("character_sanction", CHARACTER_SANCTION_FIELDS));
            }
            if open_appeal(&record) {
                actions.push(("appeal", &["appeal_status", "appeal_outcome"]));
            }
            actions
        }
    };
    if area == Area::Tickets
        && matches!(
            record.status.as_str(),
            "open" | "waiting_staff" | "waiting_user"
        )
    {
        actions.push(("assign_ticket", &["assignee", "reason"]));
    }
    if can_verify {
        actions.push(("verify_report_target", &["target", "reason"]));
    }
    if can_link {
        actions.push(("link_sanction", &["sanction", "public_outcome", "reason"]));
    }
    if appeal_step_up {
        body.push_str(&appeal_step_up_form(lang, record.id, &csrf));
    }
    for (action, fields) in &actions {
        if *action == "character_sanction" && create {
            body.push_str(&format!(
                "<h3>{}</h3>",
                text(lang, "character-sanction-title")
            ));
        }
        body.push_str(&format!("<form method=\"post\" action=\"{}/{}\"><input type=\"hidden\" name=\"_csrf\" value=\"{}\"><input type=\"hidden\" name=\"lock_version\" value=\"{}\"><input type=\"hidden\" name=\"action\" value=\"{action}\">",base(area),record.id,escape(&csrf),record.version));
        let character_form = *action == "character_sanction";
        if *action == "sanction" || character_form {
            body.push_str(&format!(
                "<input type=\"hidden\" name=\"create\" value=\"{create}\">"
            ));
        }
        for field in *fields {
            let choices: &[&str] = match (*field, area) {
                ("status", Area::Tickets) => &[
                    "open",
                    "waiting_staff",
                    "waiting_user",
                    "resolved",
                    "closed",
                ],
                ("status", Area::Reports) => report_status_choices(&record.status),
                ("status", Area::Enforcement) if create => &["active"],
                ("status", Area::Enforcement) => match record.status.as_str() {
                    "expired" => &["expired"],
                    "revoked" => &["revoked"],
                    _ => &["active", "expired", "revoked"],
                },
                ("appeal_status", _) if can_accept_appeal => &["accepted", "rejected"],
                ("appeal_status", _) => &["rejected"],
                ("category", _) => &["warning", "restriction", "suspension"],
                ("profile", _) => &["MUTE", "JAIL"],
                _ => &[],
            };
            let details = record.enforcement.as_ref();
            let value = match (*field, details) {
                ("target", Some(details)) => details.target.to_string(),
                ("category", Some(details)) => details.category.clone(),
                ("character_id", _) => character
                    .as_ref()
                    .map_or_else(String::new, |details| details.character_id.to_string()),
                ("profile", _) => character
                    .as_ref()
                    .map_or_else(String::new, |details| details.profile.as_str().into()),
                ("effective_at", Some(details)) => details.effective_at.to_string(),
                ("expires_at", Some(details)) => details
                    .expires_at
                    .map(|time| time.to_string())
                    .unwrap_or_default(),
                ("public_reason", Some(_)) if *action != "revoke_sanction" => record.title.clone(),
                ("moderator_notes", Some(_)) => record
                    .messages
                    .iter()
                    .find(|message| message.internal)
                    .map(|message| message.body.clone())
                    .unwrap_or_default(),
                _ => String::new(),
            };
            if *field == "expires_at" && create && !character_form {
                body.push_str(&format!("<p>{}</p>", text(lang, "expiry_hint")));
            }
            if character_form && matches!(*field, "target" | "character_id") {
                let readonly = if create { "" } else { " readonly" };
                body.push_str(&format!(
                    "<p><label>{}<br><input class=\"op-input\" name=\"{field}\" value=\"{}\" maxlength=\"36\" required{readonly}></label></p>",
                    text(lang, field), escape(&value)
                ));
            } else if character_form && matches!(*field, "effective_at" | "expires_at") {
                body.push_str(&format!(
                    "<p><label>{}<br><input class=\"op-input\" type=\"number\" name=\"{field}\" value=\"{}\" min=\"1\" required></label></p>",
                    text(lang, field), escape(&value)
                ));
            } else if *field == "duration_hours" {
                body.push_str(&format!(
                    "<p><label>{}<br><input class=\"op-input\" type=\"number\" name=\"duration_hours\" min=\"1\" max=\"{}\" required></label></p>",
                    text(lang, field), super::MAX_SANCTION_DURATION_HOURS
                ));
            } else if choices.is_empty() {
                body.push_str(&format!("<p><label>{}<br><textarea class=\"op-input\" name=\"{field}\" rows=\"3\" cols=\"24\" maxlength=\"8000\">{}</textarea></label></p>",text(lang,field),escape(&value)));
            } else {
                let required = if *field == "appeal_status" {
                    " required"
                } else {
                    ""
                };
                body.push_str(&format!(
                    "<p><label>{}<select class=\"op-input\" name=\"{field}\"{required}>",
                    text(
                        lang,
                        if *field == "profile" {
                            "game_profile"
                        } else {
                            field
                        }
                    )
                ));
                if *field == "appeal_status" {
                    body.push_str(&format!(
                        "<option value=\"\" selected disabled>{}</option>",
                        text(lang, "choose_decision")
                    ));
                }
                for choice in choices {
                    if *field == "profile" && !create && *choice != value {
                        continue;
                    }
                    body.push_str(&format!(
                        "<option value=\"{choice}\"{}>{}</option>",
                        if value == *choice { " selected" } else { "" },
                        text(lang, choice)
                    ));
                }
                body.push_str("</select></label></p>");
            }
        }
        if *action == "reply" {
            body.push_str(&format!("<p><label><input type=\"checkbox\" name=\"internal\" value=\"true\">{}</label></p>",text(lang,"internal")));
        }
        body.push_str(&format!(
            "<button class=\"op-button\" type=\"submit\">{}</button></form>",
            text(
                lang,
                if create && *action != "apply_sanction" {
                    "create"
                } else {
                    action
                }
            )
        ));
    }
    if !game_profiles.is_empty() {
        let form = GameSanctionForm {
            lang,
            path: base(Area::Enforcement),
            confirmation: game_sanction_confirmation_path(lang),
            request_key: Uuid::now_v7(),
            version: 1,
            profiles: game_profiles,
            csrf: &csrf,
        };
        let Ok(form) = form.render() else {
            return status(Error::Unavailable, lang);
        };
        body.push_str(&form);
    }
    shell(lang, body)
}

#[derive(Template)]
#[template(
    ext = "html",
    source = r#"
<h3 id="game-sanction">{{ self.t("issue_game_sanction") }}</h3>
<p><a href="{{ confirmation }}">{{ self.t("password-confirmation") }}</a></p>
<form method="post" action="{{ path }}/{{ request_key }}" class="op-stack">
  <input type="hidden" name="_csrf" value="{{ csrf }}">
  <input type="hidden" name="lock_version" value="{{ version }}">
  <input type="hidden" name="action" value="issue_game_sanction">
  <label class="op-field">{{ self.t("game_profile") }}
    <select class="op-input" name="profile" required>
      {% for profile in profiles %}
      <option value="{{ profile.as_str() }}">{{ self.t(profile.as_str()) }}</option>
      {% endfor %}
    </select>
  </label>
  <label class="op-field">{{ self.t("target") }} <input class="op-input" name="target" maxlength="36" required></label>
  <label class="op-field">{{ self.t("character") }} <input class="op-input" name="character" maxlength="36" required></label>
  <label class="op-field">{{ self.t("effective_at") }} <input class="op-input" type="number" name="effective_at" min="1" required></label>
  <label class="op-field">{{ self.t("expires_at") }} <input class="op-input" type="number" name="expires_at" min="1" required></label>
  <label class="op-field">{{ self.t("reason_code") }} <input class="op-input" type="number" name="reason_code" min="1" max="65535" required></label>
  <label class="op-field">{{ self.t("game_public_reason") }} <textarea class="op-input" name="public_reason" maxlength="120" required></textarea></label>
  <label class="op-field">{{ self.t("moderator_notes") }} <textarea class="op-input" name="moderator_notes" maxlength="8000"></textarea></label>
  <button class="op-button" type="submit">{{ self.t("issue_game_sanction") }}</button>
</form>
"#
)]
struct GameSanctionForm<'a> {
    lang: &'a str,
    path: &'static str,
    confirmation: String,
    request_key: Uuid,
    version: i64,
    profiles: &'a [GameSanctionProfile],
    csrf: &'a str,
}

impl GameSanctionForm<'_> {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

const APPLY_SANCTION_FIELDS: &[&str] = &[
    "target",
    "category",
    "public_reason",
    "moderator_notes",
    "duration_hours",
];
const SANCTION_FIELDS: &[&str] = &[
    "target",
    "category",
    "status",
    "public_reason",
    "moderator_notes",
    "effective_at",
    "expires_at",
];

const CHARACTER_SANCTION_FIELDS: &[&str] = &[
    "target",
    "character_id",
    "profile",
    "status",
    "public_reason",
    "moderator_notes",
    "effective_at",
    "expires_at",
];

fn enforcement_outcome_key(outcome: &EnforcementOutcome) -> &'static str {
    match outcome {
        EnforcementOutcome::PlatformLocal => "platform-local",
        EnforcementOutcome::Pending => "game-pending",
        EnforcementOutcome::StoredResult(receipt) => match receipt.state {
            EnforcementResultState::AcceptedPending => "game-pending",
            EnforcementResultState::Rejected => "game-rejected",
            EnforcementResultState::Applied
            | EnforcementResultState::Replaced
            | EnforcementResultState::Revoked
            | EnforcementResultState::Expired => "game-confirmed",
        },
    }
}

fn area_key(area: Area) -> &'static str {
    match area {
        Area::Tickets => "tickets",
        Area::Reports => "reports",
        Area::Enforcement => "enforcement",
    }
}

async fn change<A: AccountStateReader, B: Backend>(
    State(s): State<Arc<Panel<A, B>>>,
    Extension(context): Extension<CheckContext>,
    Extension(AreaConfig {
        area,
        character_enabled,
    }): Extension<AreaConfig>,
    id: Result<Path<Uuid>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
    deadline: Option<Extension<SessionMutationDeadline>>,
    request: Request,
) -> Response {
    let lang = language(&headers);
    let Ok(Path(id)) = id else {
        return (StatusCode::BAD_REQUEST, text(lang, "error-invalid")).into_response();
    };
    let deadline = deadline.as_deref();
    let input = match web::read_request(deadline, Form::<Input>::from_request(request, &())).await {
        Ok(input) => input,
        Err(status) => return status.into_response(),
    };
    let input = match input {
        Ok(Form(input)) => input,
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            return invalid_mutation(&headers);
        }
        Err(error) => return (error.status(), text(lang, "error-invalid")).into_response(),
    };
    if input.command.area() != area {
        return status(Error::Invalid, lang);
    }
    if let Command::CharacterSanction { create, .. } = &input.command
        && (!character_enabled || (*create && !s.backend.legacy_character_creation_available()))
    {
        return status(Error::NotFound, lang);
    }
    let reason = match input.reason() {
        Ok(reason) => reason,
        Err(error) => return status(error, lang),
    };
    let destination = if let Command::IssueGameSanction(sanction) = &input.command {
        if !s.game_profiles().contains(&sanction.profile) {
            return status(Error::NotFound, lang);
        }
        base(area).to_owned()
    } else {
        format!("{}/{id}", base(area))
    };
    let mut game_accept = false;
    if let Command::Appeal { appeal_status, .. } = &input.command
        && appeal_status == "accepted"
        && !id.is_nil()
        && input.lock_version > 0
        && input.command.validate().is_ok()
    {
        let (_, character) =
            match web::read_request(deadline, s.backend.load_enforcement(id, None)).await {
                Ok(Ok(record)) => record,
                Ok(Err(e)) => return status(e, lang),
                Err(code) => return code.into_response(),
            };
        if let Some(character) = character.filter(|character| character.managed_by_console) {
            if !s.game_enforcement || !s.backend.game_appeal_profile_enabled(character.profile) {
                return status(Error::NotFound, lang);
            }
            game_accept = s.appeal_mfa.is_some();
        }
    }
    match execute_with_deadline(
        &s.pool,
        &s.auth,
        &s.backend,
        context,
        (id, input.lock_version),
        &input.command,
        (deadline, reason),
    )
    .await
    {
        Ok(()) => Redirect::to(&destination).into_response(),
        Err(Error::Denied) if game_accept => (
            StatusCode::FORBIDDEN,
            shell(
                lang,
                format!(
                    r#"<p>{}</p><p><a href="{destination}">{}</a></p>"#,
                    text(lang, "error-denied"),
                    text(lang, "appeal-back"),
                ),
            ),
        )
            .into_response(),
        Err(e) => status(e, lang),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn browser_form_decodes_and_rejects_unknown_fields() {
        let input: Input = serde_urlencoded::from_str(
            "_csrf=test&lock_version=1&action=reply&body=hello&internal=true",
        )
        .unwrap();
        assert!(matches!(
            input.command,
            Command::Reply { internal: true, .. }
        ));
        let input: Input = serde_urlencoded::from_str(&format!("lock_version=1&action=sanction&status=active&target={}&category=warning&public_reason=Reason&moderator_notes=&effective_at=100&expires_at=200", Uuid::now_v7())).unwrap();
        assert_eq!(input.command.validate(), Ok(()));

        assert!(
            serde_urlencoded::from_str::<Input>(
                "lock_version=1&action=reply&body=hello&unexpected=yes"
            )
            .is_err()
        );
    }
    #[test]
    fn game_sanction_form_requires_a_timed_character_profile()
    -> Result<(), Box<dyn std::error::Error>> {
        let fields = format!(
            "lock_version=1&action=issue_game_sanction&target={}&character={}&reason_code=42&public_reason=Reason&moderator_notes=&effective_at=100",
            Uuid::now_v7(),
            Uuid::now_v7(),
        );
        for profile in ["MUTE", "JAIL"] {
            let form = format!("{fields}&profile={profile}&expires_at=200");
            let input = serde_urlencoded::from_str::<Input>(&form)?;
            assert_eq!(input.command.area(), Area::Enforcement);
            assert_eq!(input.command.validate(), Ok(()));
            assert!(
                serde_urlencoded::from_str::<Input>(&format!("{form}&decision_revision=1"))
                    .is_err()
            );
        }
        for invalid in [
            format!("{fields}&profile=BAN&expires_at=200"),
            format!("{fields}&profile=MUTE&expires_at="),
            format!("{fields}&profile=JAIL&expires_at=100"),
            format!("{fields}&profile=JAIL&expires_at=9223372036854775807"),
            format!(
                "{}&profile=MUTE&expires_at=200",
                fields.replace("reason_code=42", "reason_code=0")
            ),
        ] {
            if let Ok(input) = serde_urlencoded::from_str::<Input>(&invalid) {
                assert_eq!(input.command.validate(), Err(Error::Invalid));
            }
        }
        Ok(())
    }
    #[test]
    fn localized_labels_and_escaping() {
        assert_eq!(text("en", "internal"), "Internal staff note");
        assert_eq!(text("pl", "internal"), "Wewnętrzna notatka zespołu");
        let html = QueuePage {
            lang: "en",
            title: "Support".into(),
            error: Some("<script>\"&".into()),
            queue: None,
        }
        .render()
        .unwrap();
        assert!(!html.contains("<script>"));
        assert!(html.contains("&#60;script&#62;&#34;&#38;"));
    }

    #[tokio::test]
    async fn invalid_submissions_use_the_panel_language() {
        for (lang, message) in [
            (
                "en",
                "Some information could not be accepted. Check your input and try again.",
            ),
            (
                "pl",
                "Niektóre informacje nie zostały zaakceptowane. Sprawdź dane i spróbuj ponownie.",
            ),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("accept-language", lang.parse().unwrap());
            let response = invalid_mutation(&headers);
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let body = axum::body::to_bytes(response.into_body(), 256)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), message.as_bytes());
        }
    }
}

#[cfg(test)]
#[path = "support_pagination_tests.rs"]
mod pagination_tests;

fn shell(lang: &str, body: String) -> Response {
    axum::response::Html(format!("<!doctype html><html lang=\"{lang}\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><link rel=\"stylesheet\" href=\"/static/css/tokens.css\"><link rel=\"stylesheet\" href=\"/static/css/components.css\"><title>{}</title><body class=\"op-theme\"><main class=\"op-stack\"><h1>{}</h1>{body}</main></body></html>",text(lang,"title"),text(lang,"title"))).into_response()
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
