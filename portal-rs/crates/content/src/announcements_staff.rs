//! Staff announcement editing through the shared panel guard and announcement service.
use super::*;
use crate::preview;
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_admin::web::{PanelConfig, PortalIdentity, StaffSession};
use oteryn_ui::Chrome;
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
        .layer(Extension(accounts))
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
}
#[derive(askama::Template)]
#[template(path = "content/announcements.html", config = "src/pages/askama.toml")]
struct Page {
    lang: String,
    labels: FluentBundle<FluentResource>,
    next: u64,
    more: bool,
    csrf: String,
    action: String,
    links: Vec<(String, String, String)>,
    discovery_id: Option<Uuid>,
    version: i64,
    fields: Vec<(String, String)>,
    rows: Vec<(Uuid, String, String)>,
    history: String,
    history_label: String,
}
impl Page {
    fn labels(lang: &str) -> FluentBundle<FluentResource> {
        let source = if lang == "en" {
            include_str!("announcements_staff.en.ftl")
        } else {
            include_str!("announcements_staff.pl.ftl")
        };
        let mut bundle = FluentBundle::new(vec![lang.parse().unwrap_or_default()]);
        if let Ok(resource) = FluentResource::try_new(source.to_owned()) {
            let _ = bundle.add_resource(resource);
        }
        bundle
    }

    fn text(&self, key: &str) -> String {
        self.labels
            .get_message(&format!("announcements-{key}"))
            .and_then(|message| message.value())
            .map(|value| {
                self.labels
                    .format_pattern(value, None, &mut Vec::new())
                    .into_owned()
            })
            .unwrap_or_default()
    }
}

fn page_language(chrome: Option<Extension<Chrome>>, headers: &HeaderMap) -> String {
    chrome.map_or_else(
        || oteryn_ui::preferred_language(headers).to_owned(),
        |Extension(chrome)| chrome.lang,
    )
}

async fn index(
    State(pool): State<PgPool>,
    chrome: Option<Extension<Chrome>>,
    axum::extract::Query(q): axum::extract::Query<crate::Pagination>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let rows = sqlx::query_as("SELECT id,title,publication_state FROM announcements ORDER BY updated_at DESC,id DESC LIMIT 500 OFFSET $1").bind(q.offset(500)).fetch_all(&pool).await.map_err(unavailable)?;
    let lang = page_language(chrome, &headers);
    Ok(oteryn_web::render(&Page {
        labels: Page::labels(&lang),
        lang,
        next: q.next(),
        more: rows.len() == 500,
        csrf: String::new(),
        action: String::new(),
        discovery_id: None,
        version: 0,
        fields: vec![],
        links: vec![],
        rows,
        history: String::new(),
        history_label: String::new(),
    }))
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
    chrome: Option<Extension<Chrome>>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let fields = FIELDS
        .iter()
        .map(|name| {
            (
                (*name).to_owned(),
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
    let lang = page_language(chrome, &headers);
    let csrf = session.csrf_token().await.map_err(unavailable)?;
    Ok(oteryn_web::render(&Page {
        labels: Page::labels(&lang),
        lang,
        next: 0,
        more: false,
        csrf,
        action: "/admin/announcements".into(),
        discovery_id: None,
        version: 0,
        fields,
        links: vec![],
        rows: vec![],
        history: String::new(),
        history_label: String::new(),
    }))
}
async fn edit(
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    chrome: Option<Extension<Chrome>>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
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
        .map(|name| {
            (
                (*name).to_owned(),
                data[*name].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let lang = page_language(chrome.clone(), &headers);
    let csrf = session.csrf_token().await.map_err(unavailable)?;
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
    .map(|(locale, _, _, _)| preview::link(&base, locale, version))
    .collect();
    Ok(oteryn_web::render(&Page {
        labels: Page::labels(&lang),
        lang,
        next: 0,
        more: false,
        csrf,
        action: format!("/admin/announcements/{id}/edit"),
        version,
        links,
        discovery_id: Some(id),
        fields,
        rows: vec![],
        history: Target::Announcement(id).history_path(),
        history_label: revisions::history_label(revisions::language(chrome.as_deref())),
    }))
}

async fn history(
    State(pool): State<PgPool>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    Query(query): Query<revisions::Query>,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
) -> Result<Response, StatusCode> {
    revisions::history(
        &pool,
        Target::Announcement(id),
        revisions::language(chrome.as_deref()),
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
    Form(form): Form<revisions::Restore<i64>>,
) -> Result<Redirect, StatusCode> {
    let auth = Authorizer::new(pool.clone(), accounts);
    Announcements::new(pool)
        .save_change(&auth, context, Some(id), Edit::Restore { source, form })
        .await
        .map_err(status)?;
    Ok(editor_redirect(id))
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
    lock_version: i64,
    #[serde(flatten)]
    fields: std::collections::HashMap<String, String>,
}
type FormInput = Result<Form<Submission>, axum::extract::rejection::FormRejection>;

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
    chrome: Option<Extension<Chrome>>,
    headers: HeaderMap,
    form: FormInput,
) -> Response {
    mutate(pool, accounts, context, None, chrome, &headers, form).await
}
async fn update<A: AccountStateReader + Clone + 'static>(
    State(pool): State<PgPool>,
    Extension(accounts): Extension<A>,
    Extension(context): Extension<CheckContext>,
    chrome: Option<Extension<Chrome>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    form: FormInput,
) -> Response {
    mutate(pool, accounts, context, Some(id), chrome, &headers, form).await
}

async fn mutate<A: AccountStateReader>(
    pool: PgPool,
    accounts: A,
    context: CheckContext,
    id: Option<Uuid>,
    chrome: Option<Extension<Chrome>>,
    headers: &HeaderMap,
    form: FormInput,
) -> Response {
    let result = match form {
        Ok(Form(form)) => persist(pool, accounts, context, id, form).await,
        Err(rejection) if rejection.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            Err(StatusCode::UNPROCESSABLE_ENTITY)
        }
        Err(rejection) => return rejection.into_response(),
    };
    if matches!(result, Err(StatusCode::UNPROCESSABLE_ENTITY)) {
        if let Some(Extension(chrome)) = chrome {
            return oteryn_ui::error(&chrome, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let language = if headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("en"))
        {
            oteryn_web::Language::En
        } else {
            oteryn_web::Language::Pl
        };
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            language.text("error-422-description"),
        )
            .into_response();
    }
    result.into_response()
}
async fn persist<A: AccountStateReader>(
    pool: PgPool,
    accounts: A,
    context: CheckContext,
    id: Option<Uuid>,
    form: Submission,
) -> Result<Response, StatusCode> {
    let input = form.input()?;
    let auth = Authorizer::new(pool.clone(), accounts);
    let id = Announcements::new(pool)
        .save(&auth, context, id.map(|id| (id, form.lock_version)), input)
        .await
        .map_err(status)?;
    Ok(editor_redirect(id).into_response())
}

fn editor_redirect(id: Uuid) -> Redirect {
    Redirect::to(&format!("/admin/announcements/{id}/edit"))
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
    use askama::Template;

    #[test]
    fn editor_uses_the_requested_locale_for_labels_and_options() -> Result<(), askama::Error> {
        for (lang, heading, other, save, severity) in [
            (
                "pl",
                "Ogłoszenia",
                "Announcements",
                "Zapisz ogłoszenie",
                "Prace techniczne",
            ),
            (
                "en",
                "Announcements",
                "Ogłoszenia",
                "Save announcement",
                "Maintenance",
            ),
        ] {
            let page = Page {
                lang: lang.to_owned(),
                labels: Page::labels(lang),
                next: 0,
                more: true,
                csrf: String::new(),
                action: "/admin/announcements".into(),
                links: vec![],
                discovery_id: None,
                history: String::new(),
                history_label: String::new(),
                version: 0,
                fields: FIELDS
                    .iter()
                    .map(|name| ((*name).to_owned(), String::new()))
                    .collect(),
                rows: vec![],
            };
            let html = page.render()?;
            assert!(html.contains(&format!("<html lang=\"{lang}\">")));
            assert!(html.contains(&format!("<title>{heading}</title>")));
            assert!(!html.contains(other));
            assert!(html.contains(save));
            assert!(html.contains(&format!(
                "<option value=\"maintenance\">{severity}</option>"
            )));
            for name in FIELDS {
                assert!(!page.text(name).is_empty(), "{lang}: missing {name}");
            }
        }
        Ok(())
    }
}
