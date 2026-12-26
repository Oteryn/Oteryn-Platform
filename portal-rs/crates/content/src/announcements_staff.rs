//! Staff announcement editing through the shared panel guard and announcement service.
use super::*;
use crate::preview;
use axum::http::Uri;
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_admin::web::{PanelConfig, PortalIdentity, StaffSession};
use oteryn_web::session::BrowserSession;
use sqlx::Row;

pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let public = crate::discovery::public_router(pool.clone());
    Ok(oteryn_admin::web::configured_guard(
        admin_router(pool.clone()),
        pool,
        Permission::ManagePortalAnnouncements,
    )?
    .merge(public))
}
pub fn admin_router(pool: PgPool) -> Router {
    routes(pool.clone(), PortalIdentity::configured(pool))
}
pub fn staff_router<I: StaffSession, A: AccountStateReader + Clone + 'static>(
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
) -> Router {
    oteryn_admin::web::guarded(
        routes(pool.clone(), accounts.clone()),
        pool,
        config,
        identity,
        accounts,
        Permission::ManagePortalAnnouncements,
    )
}
fn routes<A: AccountStateReader + Clone + 'static>(pool: PgPool, accounts: A) -> Router {
    Router::new()
        .route("/admin/announcements", get(index).post(create::<A>))
        .route("/admin/announcements/create", get(new))
        .route(
            "/admin/announcements/{id}/edit",
            get(edit).post(update::<A>),
        )
        .route("/admin/announcements/{id}/revisions", get(history))
        .route(
            "/admin/announcements/{id}/revisions/{source}/restore",
            post(restore::<A>),
        )
        .route(
            "/admin/announcements/{id}/preview/{locale}/{revision}",
            get(preview),
        )
        .with_state(pool)
        .layer(axum::middleware::from_fn(
            crate::editorial::localized_validation,
        ))
        .layer(Extension(accounts))
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
}
fn suffix(uri: &Uri) -> &'static str {
    for pair in uri.query().unwrap_or_default().split('&') {
        match pair {
            "lang=en" => return "?lang=en",
            "lang=pl" => return "?lang=pl",
            _ => {}
        }
    }
    ""
}

fn language(uri: &Uri, headers: &HeaderMap) -> &'static str {
    suffix(uri)
        .strip_prefix("?lang=")
        .unwrap_or_else(|| oteryn_ui::preferred_language(headers))
}

#[derive(askama::Template)]
#[template(path = "content/announcements.html", config = "src/pages/askama.toml")]
struct Page {
    suffix: &'static str,
    lang: &'static str,
    messages: fluent_bundle::FluentBundle<fluent_bundle::FluentResource>,
    next: u64,
    more: bool,
    csrf: String,
    request_key: Option<Uuid>,
    action: String,
    links: Vec<(String, String)>,
    discovery_id: Option<Uuid>,
    version: i64,
    fields: Vec<(&'static str, String)>,
    rows: Vec<(Uuid, String, String, String)>,
    history: String,
    history_label: String,
}
impl Page {
    fn text(&self, key: &str) -> String {
        crate::media::label(&self.messages, key)
    }

    fn field_label(&self, field: &str) -> String {
        self.text(&format!("announcements-{field}"))
    }

    fn response(&self) -> Response {
        let mut response = oteryn_web::render(self);
        response.headers_mut().insert(
            header::CONTENT_LANGUAGE,
            header::HeaderValue::from_static(self.lang),
        );
        response
    }
}

fn messages(
    lang: &str,
) -> Result<fluent_bundle::FluentBundle<fluent_bundle::FluentResource>, StatusCode> {
    let source = if lang == "en" {
        include_str!("announcements_staff.en.ftl")
    } else {
        include_str!("announcements_staff.pl.ftl")
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![lang.parse().map_err(unavailable)?]);
    let resource = fluent_bundle::FluentResource::try_new(source.to_owned())
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    bundle
        .add_resource(resource)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(bundle)
}

async fn index(
    State(pool): State<PgPool>,
    axum::extract::Query(q): axum::extract::Query<crate::Pagination>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let lang = language(&uri, &headers);
    let rows = sqlx::query_as(
        "SELECT id, CASE WHEN $2='pl' THEN coalesce(title_pl,title) ELSE title END,
         publication_state, CASE WHEN $2='pl' AND title_pl IS NOT NULL THEN 'pl' ELSE 'en' END
         FROM announcements ORDER BY updated_at DESC,id DESC LIMIT 500 OFFSET $1",
    )
    .bind(q.offset(500))
    .bind(lang)
    .fetch_all(&pool)
    .await
    .map_err(unavailable)?;
    Ok(Page {
        suffix: suffix(&uri),
        lang,
        messages: messages(lang)?,
        next: q.next(),
        more: rows.len() == 500,
        csrf: String::new(),
        request_key: None,
        action: String::new(),
        discovery_id: None,
        version: 0,
        fields: vec![],
        links: vec![],
        rows,
        history: String::new(),
        history_label: String::new(),
    }
    .response())
}
const FIELDS: [&str; 12] = [
    "publication_state",
    "severity",
    "starts_at",
    "ends_at",
    "title",
    "body",
    "action_label",
    "action_url",
    "title_pl",
    "body_pl",
    "action_label_pl",
    "translation_published_at",
];
fn unavailable(_: impl std::fmt::Display) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}
async fn new(
    Extension(session): Extension<BrowserSession>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let lang = language(&uri, &headers);
    let fields = FIELDS
        .iter()
        .map(|name| {
            (
                *name,
                match *name {
                    "publication_state" => "draft".into(),
                    "severity" => "info".into(),
                    "starts_at" => OffsetDateTime::now_utc()
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap_or_default(),
                    _ => String::new(),
                },
            )
        })
        .collect();
    let csrf = session.csrf_token().await.map_err(unavailable)?;
    Ok(Page {
        suffix: suffix(&uri),
        lang,
        messages: messages(lang)?,
        next: 0,
        more: false,
        csrf,
        action: format!("/admin/announcements{}", suffix(&uri)),
        request_key: Some(Uuid::now_v7()),
        discovery_id: None,
        version: 0,
        fields,
        links: vec![],
        rows: vec![],
        history: String::new(),
        history_label: String::new(),
    }
    .response())
}
async fn edit(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    Extension(session): Extension<BrowserSession>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let lang = language(&uri, &headers);
    let row =
        sqlx::query("SELECT to_jsonb(a) AS data,lock_version FROM announcements a WHERE id=$1")
            .bind(id)
            .fetch_optional(&pool)
            .await
            .map_err(unavailable)?
            .ok_or(StatusCode::NOT_FOUND)?;
    let data: serde_json::Value = row.get("data");
    let fields = FIELDS
        .iter()
        .map(|name| (*name, data[*name].as_str().unwrap_or_default().to_owned()))
        .collect();
    let version: i64 = row.get("lock_version");
    let base = format!("/admin/announcements/{id}");
    let links = [
        ("en", "title", "body", "action_label"),
        ("pl", "title_pl", "body_pl", "action_label_pl"),
    ]
    .into_iter()
    .filter(|(_, title, body, label)| {
        preview_complete(
            data[title].as_str().unwrap_or_default(),
            data[body].as_str().unwrap_or_default(),
            data["action_url"].as_str(),
            data[label].as_str(),
        )
    })
    .map(|(locale, _, _, _)| {
        let (url, target, _) = preview::link(&base, locale, version);
        (url, target)
    })
    .collect();
    let csrf = session.csrf_token().await.map_err(unavailable)?;
    Ok(Page {
        suffix: suffix(&uri),
        lang,
        messages: messages(lang)?,
        next: 0,
        more: false,
        csrf,
        action: format!("/admin/announcements/{id}/edit{}", suffix(&uri)),
        version,
        links,
        discovery_id: Some(id),
        request_key: None,
        fields,
        rows: vec![],
        history: Target::Announcement(id).history_path(),
        history_label: revisions::history_label(lang),
    }
    .response())
}

async fn history(
    State(pool): State<PgPool>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    Query(query): Query<revisions::Query>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    revisions::history(
        &pool,
        Target::Announcement(id),
        language(&uri, &headers),
        query,
        &session,
    )
    .await
}

async fn restore<A: AccountStateReader + Clone + 'static>(
    State(pool): State<PgPool>,
    Extension(accounts): Extension<A>,
    Extension(context): Extension<CheckContext>,
    Path((id, source)): Path<(Uuid, i64)>,
    uri: Uri,
    Form(form): Form<revisions::Restore<i64>>,
) -> Result<Redirect, StatusCode> {
    let auth = Authorizer::new(pool.clone(), accounts);
    Announcements::new(pool)
        .save_change(
            &auth,
            context,
            Some(id),
            Edit::Restore { source, form },
            None,
        )
        .await
        .map_err(status)?;
    Ok(editor_redirect(id, suffix(&uri)))
}

async fn preview(
    State(pool): State<PgPool>,
    Extension(_): Extension<CheckContext>,
    Path((id, lang, revision)): Path<(Uuid, String, i64)>,
) -> Result<Response, StatusCode> {
    let lang = preview::locale(&lang)?;
    let row: Announcement = sqlx::query_as(
        "SELECT id,CASE WHEN $2='pl' THEN title_pl ELSE title END AS title,
                CASE WHEN $2='pl' THEN body_pl ELSE body END AS body,severity,
                CASE WHEN $2='pl' THEN action_label_pl ELSE action_label END AS action_label,
                action_url
         FROM announcements WHERE id=$1 AND lock_version=$3
         AND ($2='en' OR (title_pl IS NOT NULL AND body_pl IS NOT NULL))",
    )
    .bind(id)
    .bind(lang)
    .bind(revision)
    .fetch_optional(&pool)
    .await
    .map_err(unavailable)?
    .filter(|row: &Announcement| {
        preview_complete(
            &row.title,
            &row.body,
            row.action_url.as_deref(),
            row.action_label.as_deref(),
        )
    })
    .ok_or(StatusCode::NOT_FOUND)?;
    Ok(preview::response(
        crate::today::preview_announcement(lang, row),
        lang,
    ))
}

fn preview_complete(title: &str, body: &str, url: Option<&str>, label: Option<&str>) -> bool {
    preview::complete(title, body)
        && (url.is_none() || label.is_some_and(|label| !label.trim().is_empty()))
}

#[derive(Deserialize)]
struct Submission {
    request_key: Option<Uuid>,
    lock_version: i64,
    #[serde(flatten)]
    fields: std::collections::HashMap<String, String>,
}
impl Submission {
    fn input(&self) -> Result<Input, StatusCode> {
        let field = |name: &str| self.fields.get(name).cloned().unwrap_or_default();
        let optional = |name: &str| {
            let value = field(name);
            (!value.is_empty()).then_some(value)
        };
        let stamp = |name: &str| -> Result<Option<OffsetDateTime>, StatusCode> {
            optional(name)
                .map(|value| parse_stamp(&value).map_err(status))
                .transpose()
        };
        Ok(Input {
            publication_state: field("publication_state"),
            severity: field("severity"),
            starts_at: stamp("starts_at")?.ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
            ends_at: stamp("ends_at")?,
            title: field("title"),
            body: field("body"),
            action_label: optional("action_label"),
            action_url: optional("action_url"),
            title_pl: optional("title_pl"),
            body_pl: optional("body_pl"),
            action_label_pl: optional("action_label_pl"),
            translation_published_at: stamp("translation_published_at")?,
        })
    }
}
async fn create<A: AccountStateReader + Clone + 'static>(
    State(pool): State<PgPool>,
    Extension(accounts): Extension<A>,
    Extension(context): Extension<CheckContext>,
    uri: Uri,
    Form(form): Form<Submission>,
) -> Result<Response, StatusCode> {
    persist(pool, accounts, context, None, form, suffix(&uri)).await
}
async fn update<A: AccountStateReader + Clone + 'static>(
    State(pool): State<PgPool>,
    Extension(accounts): Extension<A>,
    Extension(context): Extension<CheckContext>,
    Path(id): Path<Uuid>,
    uri: Uri,
    Form(form): Form<Submission>,
) -> Result<Response, StatusCode> {
    persist(pool, accounts, context, Some(id), form, suffix(&uri)).await
}
async fn persist<A: AccountStateReader>(
    pool: PgPool,
    accounts: A,
    context: CheckContext,
    id: Option<Uuid>,
    form: Submission,
    suffix: &str,
) -> Result<Response, StatusCode> {
    let input = form.input()?;
    let auth = Authorizer::new(pool.clone(), accounts);
    let id = Announcements::new(pool)
        .save_with_key(
            &auth,
            context,
            id.map(|id| (id, form.lock_version)),
            input,
            form.request_key,
        )
        .await
        .map_err(status)?;
    Ok(editor_redirect(id, suffix).into_response())
}

fn editor_redirect(id: Uuid, suffix: &str) -> Redirect {
    Redirect::to(&format!("/admin/announcements/{id}/edit{suffix}"))
}

fn status(error: Error) -> StatusCode {
    match error {
        Error::Conflict => StatusCode::CONFLICT,
        Error::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Revision(error) => error.status(),
        Error::Authorization(oteryn_admin::rbac::Error::Denied) => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcement_language_keeps_only_supported_overrides()
    -> Result<(), axum::http::uri::InvalidUri> {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT_LANGUAGE,
            header::HeaderValue::from_static("en"),
        );
        for (query, lang, expected) in [
            ("", "en", ""),
            ("?lang=fr", "en", ""),
            ("?page=2&lang=pl", "pl", "?lang=pl"),
            ("?lang=en&lang=pl", "en", "?lang=en"),
        ] {
            let uri = format!("/admin/announcements{query}").parse()?;
            assert_eq!(language(&uri, &headers), lang);
            assert_eq!(suffix(&uri), expected);
        }
        Ok(())
    }
}
