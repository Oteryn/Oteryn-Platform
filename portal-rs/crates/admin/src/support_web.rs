//! Guarded SSR support routes composed with an authoritative support domain adapter.
use super::*;
use crate::web::{self, PanelConfig, StaffSession};
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_web::session::BrowserSession;
use std::sync::Arc;

struct Panel<A, B> {
    pool: PgPool,
    auth: Authorizer<A>,
    backend: B,
}
const MAX_PAGE: u32 = 10000;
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
    #[serde(rename = "_csrf", default)]
    _csrf: Option<String>,
    #[serde(flatten)]
    command: Command,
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
            ),
            backend: backend.clone(),
        });
        routes = routes.merge(web::configured_guard_from(
            area_routes(area, state, character_enabled),
            pool.clone(),
            area.permission(),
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
            auth: Authorizer::new(pool.clone(), accounts.clone()),
            backend: backend.clone(),
        });
        routes = routes.merge(web::guarded(
            area_routes(area, state, false),
            pool.clone(),
            config.clone(),
            identity.clone(),
            accounts.clone(),
            area.permission(),
        ));
    }
    routes
}
fn base(area: Area) -> &'static str {
    match area {
        Area::Tickets => "/admin/support/tickets",
        Area::Reports => "/admin/moderation/reports",
        Area::Enforcement => "/admin/moderation/enforcement",
    }
}
fn area_routes<A: AccountStateReader + 'static, B: Backend>(
    area: Area,
    state: Arc<Panel<A, B>>,
    character_enabled: bool,
) -> Router {
    let routes = Router::new();
    let routes = if area == Area::Enforcement {
        routes.route("/admin/moderation/enforcement/create", get(create_page))
    } else {
        routes
    };
    routes
        .route(base(area), get(list::<A, B>))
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
fn status(error: Error) -> Response {
    match error {
        Error::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        Error::Denied => StatusCode::FORBIDDEN,
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Conflict => StatusCode::CONFLICT,
    }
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
fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn shell(lang: &str, body: String) -> Response {
    axum::response::Html(format!("<!doctype html><html lang=\"{lang}\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><link rel=\"stylesheet\" href=\"/static/css/tokens.css\"><link rel=\"stylesheet\" href=\"/static/css/components.css\"><title>{}</title><body class=\"op-theme\"><main class=\"op-stack\"><h1>{}</h1>{body}</main></body></html>",text(lang,"title"),text(lang,"title"))).into_response()
}
async fn list<A: AccountStateReader, B: Backend>(
    State(s): State<Arc<Panel<A, B>>>,
    Extension(area): Extension<Area>,
    Query(paging): Query<Paging>,
    headers: HeaderMap,
) -> Response {
    let page = paging.page.unwrap_or(1);
    if page == 0 || page > MAX_PAGE {
        return status(Error::Invalid);
    }
    let records = match s.backend.list(area, page).await {
        Ok(v) => v,
        Err(e) => return status(e),
    };
    if records.len() > 30 || records.iter().any(|record| !valid_record(area, record)) {
        return status(Error::Unavailable);
    }
    let lang = language(&headers);
    let has_next = if records.len() == 30 && page < MAX_PAGE {
        match s.backend.list(area, page + 1).await {
            Ok(rows) => !rows.is_empty(),
            Err(e) => return status(e),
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
            "<li><a href=\"/admin/moderation/enforcement/create\">{}</a></li>",
            text(lang, "create")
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
    if id.is_nil() {
        return status(Error::Invalid);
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
        Err(e) => return status(e),
    };
    if record.id != id
        || !valid_record(area, &record)
        || character
            .as_ref()
            .is_some_and(|details| !uuid_v7(details.character_id) || record.enforcement.is_none())
    {
        return status(Error::Unavailable);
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
    render_record(
        area,
        record,
        session,
        headers,
        RecordView {
            character_cases,
            character_enabled,
            character,
            ..Default::default()
        },
    )
    .await
}
async fn create_page(
    Extension(session): Extension<BrowserSession>,
    Extension(config): Extension<AreaConfig>,
    headers: HeaderMap,
) -> Response {
    let record = Record {
        id: Uuid::now_v7(),
        version: 1,
        title: text(language(&headers), "create"),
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
        session,
        headers,
        RecordView {
            create: true,
            character_enabled: config.character_enabled,
            ..Default::default()
        },
    )
    .await
}
async fn render_record(
    area: Area,
    record: Record,
    session: BrowserSession,
    headers: HeaderMap,
    view: RecordView,
) -> Response {
    let RecordView {
        create,
        character_cases,
        character_enabled,
        character,
    } = view;
    let csrf = match session.csrf_token().await {
        Ok(v) => v,
        Err(_) => return status(Error::Unavailable),
    };
    let lang = language(&headers);
    let mut body = format!("<h2>{}</h2>", escape(&record.title));
    body.push_str(&format!(
        "<nav class=\"op-row\" aria-label=\"{}\"><a href=\"/admin\">{}</a><a href=\"{}\">{}</a></nav>",
        text(lang, "title"), text(lang, "administration"), base(area), text(lang, area_key(area)),
    ));
    if let Some(character) = &character {
        body.push_str(&format!(
            "<p>{} · <code>{}</code></p><p>{}</p>",
            text(lang, "character_id"),
            character.character_id,
            text(lang, enforcement_outcome_key(&character.outcome)),
        ));
    }
    if !create {
        let platform_status = escape(&text(lang, &record.status));
        if character.is_some() {
            body.push_str(&format!(
                "<p>{} · {platform_status}</p>",
                text(lang, "platform-decision")
            ));
        } else {
            body.push_str(&format!("<p>{platform_status}</p>"));
        }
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
                if message.internal {
                    "internal"
                } else {
                    "public"
                }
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
    let actions: Vec<(&str, &[&str])> = match area {
        Area::Tickets => vec![("reply", &["body"]), ("ticket_status", &["status"])],
        Area::Reports if report_status_choices(&record.status).is_empty() => vec![],
        Area::Reports => vec![("moderate", &["status", "public_outcome", "moderator_notes"])],
        Area::Enforcement => {
            let mut actions = Vec::new();
            if character.is_none() {
                if record.status == "pending" {
                    actions.push(("approve_sanction", &[][..]));
                } else {
                    actions.push(("sanction", SANCTION_FIELDS));
                }
            }
            if character_enabled && (create || character.is_some()) {
                actions.push(("character_sanction", CHARACTER_SANCTION_FIELDS));
            }
            if record.status != "pending"
                && record
                    .appeal_status
                    .as_deref()
                    .is_some_and(|status| matches!(status, "requested" | "reviewing"))
            {
                actions.push(("appeal", &["appeal_status", "appeal_outcome"]));
            }
            actions
        }
    };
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
                ("appeal_status", _) => &["reviewing", "accepted", "rejected"],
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
                ("public_reason", Some(_)) => record.title.clone(),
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
            } else if choices.is_empty() {
                body.push_str(&format!("<p><label>{}<br><textarea class=\"op-input\" name=\"{field}\" rows=\"3\" cols=\"24\" maxlength=\"8000\">{}</textarea></label></p>",text(lang,field),escape(&value)));
            } else {
                body.push_str(&format!(
                    "<p><label>{}<select class=\"op-input\" name=\"{field}\">",
                    text(lang, field)
                ));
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
            text(lang, action)
        ));
    }
    shell(lang, body)
}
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
    Path(id): Path<Uuid>,
    Form(input): Form<Input>,
) -> Response {
    if input.command.area() != area {
        return status(Error::Invalid);
    }
    if !character_enabled && matches!(input.command, Command::CharacterSanction { .. }) {
        return status(Error::NotFound);
    }
    match execute(
        &s.pool,
        &s.auth,
        &s.backend,
        context,
        id,
        input.lock_version,
        &input.command,
    )
    .await
    {
        Ok(()) => Redirect::to(&format!("{}/{id}", base(area))).into_response(),
        Err(e) => status(e),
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
    fn localized_labels_and_escaping() {
        assert_eq!(text("en", "internal"), "Internal staff note");
        assert_eq!(text("pl", "internal"), "Wewnętrzna notatka zespołu");
        assert!(!escape("<script>\"&").contains('<'));
    }
}

#[cfg(test)]
#[path = "support_pagination_tests.rs"]
mod pagination_tests;
