use super::{
    BrowserState, Error, Mode, PATH, catalog, platform_grant, sql,
    write::{self, Action, Mutation, Params},
};
use crate::{
    rbac::{self, AccountStateReader, CheckContext, MutationAuthorization, Permission},
    web,
};
use askama::Template;
use axum::{
    Extension, Form,
    extract::{FromRequest, Path, Query, Request},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use oteryn_identity::{credentials, mfa};
use oteryn_web::{
    Language,
    ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession},
};
use std::sync::Arc;

#[derive(Template)]
#[template(path = "admin/data_browser/page.html", config = "src/web_askama.toml")]
struct Page {
    lang: &'static str,
    csrf: String,
    may_manage: bool,
    sudo: bool,
    requires_totp: bool,
    location: Location,
    content: Content,
    notice: Option<String>,
}

struct Location {
    table: Option<String>,
    table_url: String,
    row_url: String,
}

enum Content {
    Index(Vec<(catalog::Summary, String)>),
    List(List),
    Record(Record),
    Error,
}

struct List {
    headers: Vec<String>,
    visible: Vec<String>,
    rows: Vec<(Vec<Option<String>>, String)>,
    navigable: bool,
    selection: sql::Browse,
    page: u32,
    previous: Option<String>,
    next: Option<String>,
}

struct Record {
    fields: Vec<Field>,
    version: String,
    insert: bool,
    reason: String,
}

struct Field {
    name: String,
    kind: String,
    value: Option<String>,
    input: String,
    nullable: bool,
    null: bool,
    writable: bool,
}

impl Page {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn respond(self, status: StatusCode) -> Response {
        let mut response = oteryn_web::render(&self);
        if response.status().is_success() {
            *response.status_mut() = status;
        }
        response
    }

    async fn prepare<A: AccountStateReader>(
        panel: &BrowserState<A>,
        context: CheckContext,
        session: &BrowserSession,
        mode: Mode,
        lang: &'static str,
    ) -> Result<Self, Error> {
        require(panel, context, Permission::ViewDataBrowser).await?;
        let may_manage = if mode == Mode::Write {
            match require(panel, context, Permission::ManageDataBrowser).await {
                Ok(()) => true,
                Err(Error::Denied | Error::Authorization(rbac::Error::Denied)) => false,
                Err(error) => return Err(error),
            }
        } else {
            false
        };
        let sudo = if let (true, Some(proof)) = (may_manage, context.session_proof) {
            credentials::sudo_account(&panel.pool, &proof.session_hash).await?
                == Some(context.account)
        } else {
            false
        };
        Ok(Self {
            lang,
            csrf: if may_manage {
                session.csrf_token().await?
            } else {
                String::new()
            },
            may_manage,
            sudo,
            requires_totp: may_manage
                && !sudo
                && mfa::confirmed(&panel.pool, context.account).await?,
            location: Location {
                table: None,
                table_url: String::new(),
                row_url: String::new(),
            },
            content: Content::Error,
            notice: None,
        })
    }

    fn at_table(&mut self, name: &str) {
        self.location.table = Some(name.to_owned());
        self.location.table_url = table_path(name);
    }
}

pub(super) fn text(lang: &str, key: &str) -> String {
    let Ok(locale) = lang.parse::<unic_langid::LanguageIdentifier>() else {
        return String::new();
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![locale]);
    let source = if lang == "en" {
        include_str!("../../../../templates/admin/data_browser/en.ftl")
    } else {
        include_str!("../../../../templates/admin/data_browser/pl.ftl")
    };
    let Ok(resource) = fluent_bundle::FluentResource::try_new(source.to_owned()) else {
        return String::new();
    };
    if bundle.add_resource(resource).is_err() {
        return String::new();
    }
    web::message(&bundle, key)
}

impl Record {
    fn new(table: &catalog::Table, row: Option<sql::Row>, form: &Params) -> Self {
        let insert = row.is_none();
        let fields = table
            .columns
            .iter()
            .enumerate()
            .filter(|(_, column)| !insert || !table.masked(column))
            .map(|(index, column)| {
                let value = row.as_ref().and_then(|row| row.cells[index].clone());
                let name = &column.name;
                let input = form
                    .get(&format!("value.{name}"))
                    .or(value.as_ref())
                    .cloned()
                    .unwrap_or_default();
                Field {
                    name: name.clone(),
                    kind: column.cast.clone(),
                    null: !insert
                        && (form.contains_key(&format!("null.{name}"))
                            || (!form.contains_key(&format!("value.{name}")) && value.is_none())),
                    nullable: column.nullable && !insert,
                    writable: table.writable(column, insert),
                    value,
                    input,
                }
            })
            .collect();
        Self {
            fields,
            version: row.map(|row| row.version).unwrap_or_default(),
            insert,
            reason: form.get("reason").cloned().unwrap_or_default(),
        }
    }
}

fn language(requested: Option<&str>, headers: &HeaderMap) -> &'static str {
    match requested {
        Some("pl") => "pl",
        Some("en") => "en",
        _ => web::language(headers),
    }
}

fn table_path(name: &str) -> String {
    use std::fmt::Write;
    let mut path = format!("{PATH}/");
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~') {
            path.push(char::from(byte));
        } else {
            let _ = write!(&mut path, "%{byte:02X}");
        }
    }
    path
}

fn url(path: &str, params: &[(&str, &str)]) -> Result<String, Error> {
    let query =
        serde_urlencoded::to_string(params).map_err(|_| Error::Invalid("invalid-selection"))?;
    Ok(format!("{path}?{query}"))
}

fn row_url(
    path: &str,
    table: &catalog::Table,
    locator: &[String],
    lang: &str,
) -> Result<String, Error> {
    let columns = table.pk();
    let keys: Vec<_> = columns
        .iter()
        .map(|column| write::pk_parameter(&column.name, columns.len()))
        .collect();
    let mut parameters = vec![("lang", lang)];
    parameters.extend(
        keys.iter()
            .map(String::as_str)
            .zip(locator.iter().map(String::as_str)),
    );
    url(&format!("{path}/row"), &parameters)
}

fn list_url(path: &str, lang: &str, selection: &sql::Browse, page: u32) -> Result<String, Error> {
    let page = page.to_string();
    let mut parameters: Vec<(&str, &str)> = vec![("lang", lang), ("page", &page)];
    for (key, value) in [
        ("filter", &selection.filter),
        ("op", &selection.op),
        ("value", &selection.value),
        ("sort", &selection.sort),
        ("direction", &selection.direction),
    ] {
        if let Some(value) = value {
            parameters.push((key, value));
        }
    }
    url(path, &parameters)
}

async fn require<A: AccountStateReader>(
    panel: &BrowserState<A>,
    context: CheckContext,
    permission: Permission,
) -> Result<(), Error> {
    panel.auth.check(context, permission).await?;
    if !platform_grant(&panel.pool, context.account, permission).await? {
        return Err(Error::Denied);
    }
    Ok(())
}

type Browser = (
    Extension<CheckContext>,
    Extension<BrowserSession>,
    Extension<Mode>,
);
type RateLimit = (Extension<RateLimiter>, ClientSource);

pub(super) async fn index<A: AccountStateReader + 'static>(
    Extension(panel): Extension<Arc<BrowserState<A>>>,
    (Extension(context), Extension(session), Extension(mode)): Browser,
    headers: HeaderMap,
    Query(query): Query<Params>,
) -> Result<Response, Error> {
    let lang = language(query.get("lang").map(String::as_str), &headers);
    let mut page = Page::prepare(&panel, context, &session, mode, lang).await?;
    page.content = Content::Index(
        catalog::tables(&panel.pool)
            .await?
            .into_iter()
            .map(|table| {
                let path = table_path(&table.name);
                (table, path)
            })
            .collect(),
    );
    Ok(page.respond(StatusCode::OK))
}

pub(super) async fn browse<A: AccountStateReader + 'static>(
    Extension(panel): Extension<Arc<BrowserState<A>>>,
    (Extension(context), Extension(session), Extension(mode)): Browser,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(selection): Query<sql::Browse>,
) -> Result<Response, Error> {
    let lang = language(selection.lang.as_deref(), &headers);
    let mut page = Page::prepare(&panel, context, &session, mode, lang).await?;
    let proof = context.session_proof.ok_or(Error::Denied)?;
    let mut tx = panel.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let table = catalog::table(&mut tx, &name, panel.reviewed).await?;
    page.at_table(&table.name);
    page.may_manage &= table.editable();
    let mut rows = match sql::browse(&mut tx, &table, &selection, &proof.session_hash).await {
        Ok(rows) => rows,
        Err(Error::Invalid(key)) => {
            page.notice = Some(page.t(key));
            return Ok(page.respond(StatusCode::UNPROCESSABLE_ENTITY));
        }
        Err(error) => return Err(error),
    };
    tx.commit().await?;
    let number = selection.page.unwrap_or(1).max(1);
    let path = &page.location.table_url;
    let more = rows.len() > sql::PAGE_SIZE as usize;
    rows.truncate(sql::PAGE_SIZE as usize);
    let navigable = !table.pk().is_empty();
    page.content = Content::List(List {
        headers: table
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect(),
        visible: table
            .columns
            .iter()
            .filter(|column| !table.masked(column))
            .map(|column| column.name.clone())
            .collect(),
        rows: rows
            .into_iter()
            .map(|row| {
                let url = if navigable {
                    row_url(path, &table, &row.locator, lang)?
                } else {
                    String::new()
                };
                Ok((
                    row.cells
                        .into_iter()
                        .map(|cell| cell.map(sql::abbreviate))
                        .collect(),
                    url,
                ))
            })
            .collect::<Result<_, Error>>()?,
        navigable,
        page: number,
        previous: (number > 1)
            .then(|| list_url(path, lang, &selection, number - 1))
            .transpose()?,
        next: number
            .checked_add(1)
            .filter(|_| more)
            .map(|next| list_url(path, lang, &selection, next))
            .transpose()?,
        selection,
    });
    Ok(page.respond(StatusCode::OK))
}

async fn load_record<A>(
    panel: &BrowserState<A>,
    context: CheckContext,
    page: &mut Page,
    name: &str,
    query: &Params,
    insert: bool,
    form: &Params,
) -> Result<(), Error> {
    let mut tx = panel.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let table = catalog::table(&mut tx, name, panel.reviewed).await?;
    page.at_table(&table.name);
    page.may_manage &= table.editable();
    if insert && !page.may_manage {
        return Err(Error::Denied);
    }
    let row = if insert {
        page.location.row_url = format!("{}/insert?lang={}", page.location.table_url, page.lang);
        None
    } else {
        let proof = context.session_proof.ok_or(Error::Denied)?;
        let pk = write::locator(&table, query)?;
        page.location.row_url = row_url(&page.location.table_url, &table, &pk, page.lang)?;
        Some(sql::row(&mut tx, &table, &pk, &proof.session_hash, None).await?)
    };
    tx.commit().await?;
    let mut record = Record::new(&table, row, form);
    if let Some(version) = form.get("version") {
        record.version.clone_from(version);
    }
    page.content = Content::Record(record);
    Ok(())
}

pub(super) async fn record<A: AccountStateReader + 'static>(
    Extension(panel): Extension<Arc<BrowserState<A>>>,
    (Extension(context), Extension(session), Extension(mode)): Browser,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(query): Query<Params>,
) -> Result<Response, Error> {
    let lang = language(query.get("lang").map(String::as_str), &headers);
    let mut page = Page::prepare(&panel, context, &session, mode, lang).await?;
    load_record(
        &panel,
        context,
        &mut page,
        &name,
        &query,
        false,
        &Params::new(),
    )
    .await?;
    Ok(page.respond(StatusCode::OK))
}

pub(super) async fn new_row<A: AccountStateReader + 'static>(
    Extension(panel): Extension<Arc<BrowserState<A>>>,
    (Extension(context), Extension(session), Extension(mode)): Browser,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(query): Query<Params>,
) -> Result<Response, Error> {
    let lang = language(query.get("lang").map(String::as_str), &headers);
    let mut page = Page::prepare(&panel, context, &session, mode, lang).await?;
    if !page.may_manage {
        return Err(Error::Denied);
    }
    load_record(
        &panel,
        context,
        &mut page,
        &name,
        &query,
        true,
        &Params::new(),
    )
    .await?;
    Ok(page.respond(StatusCode::OK))
}

async fn quota(
    (Extension(limiter), ClientSource(peer)): RateLimit,
    context: CheckContext,
    lang: &'static str,
) -> Option<Response> {
    let mut keys = Keys::source(peer);
    keys.account = Some(context.account.to_string());
    limiter
        .check(NamedPolicy::IdentitySecurityMutation, &[keys])
        .await
        .err()
        .map(|denial| {
            denial.response(
                if lang == "en" {
                    Language::En
                } else {
                    Language::Pl
                },
                false,
            )
        })
}

async fn submit<A: AccountStateReader>(
    panel: &BrowserState<A>,
    (Extension(context), Extension(session), Extension(mode)): Browser,
    authority: &MutationAuthorization,
    rate: RateLimit,
    name: &str,
    query: &Params,
    (request, insert): (Request, bool),
) -> Result<Response, Error> {
    let lang = language(query.get("lang").map(String::as_str), request.headers());
    let mut page = Page::prepare(panel, context, &session, mode, lang).await?;
    if !page.may_manage {
        return Err(Error::Denied);
    }
    if let Some(response) = quota(rate, context, lang).await {
        return Ok(response);
    }
    let Form(form) = match Form::<Params>::from_request(request, &()).await {
        Ok(form) => form,
        Err(error) => return Ok(error.into_response()),
    };
    let action = if insert {
        Action::Insert
    } else {
        match form.get("action").map(String::as_str) {
            Some("edit") => Action::Edit,
            Some("delete") => Action::Delete,
            _ => return Err(Error::Invalid("invalid-selection")),
        }
    };
    let request = Mutation {
        table: name,
        reviewed: panel.reviewed,
        query,
        form: &form,
        action,
    };
    let error = match write::mutate(&panel.pool, authority, context, &request).await {
        Ok(()) => {
            return Ok(Redirect::to(&format!("{}?lang={lang}", table_path(name))).into_response());
        }
        Err(error) => error,
    };
    let (status, notice) = match error {
        Error::ConfirmationRequired => (StatusCode::FORBIDDEN, page.t("confirmation-required")),
        Error::Stale => (StatusCode::CONFLICT, page.t("stale")),
        Error::Invalid(key) => (StatusCode::UNPROCESSABLE_ENTITY, page.t(key)),
        Error::FormDatabase(message) => (StatusCode::UNPROCESSABLE_ENTITY, message),
        error => return Err(error),
    };
    page.at_table(name);
    page.notice = Some(notice);
    if status == StatusCode::FORBIDDEN {
        page.sudo = false;
    }
    if status != StatusCode::CONFLICT {
        match load_record(panel, context, &mut page, name, query, insert, &form).await {
            Ok(()) | Err(Error::NotFound) => (),
            Err(error) => return Err(error),
        }
    } else {
        let path = format!("{}/row", page.location.table_url);
        let mut query = query.clone();
        query.insert("lang".into(), lang.into());
        let params: Vec<_> = query
            .iter()
            .filter(|(key, _)| *key == "lang" || *key == "pk" || key.starts_with("pk."))
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        page.location.row_url = url(&path, &params)?;
    }
    Ok(page.respond(status))
}

pub(super) async fn change_row<A: AccountStateReader + 'static>(
    Extension(panel): Extension<Arc<BrowserState<A>>>,
    browser: Browser,
    Extension(authority): Extension<MutationAuthorization>,
    rate: RateLimit,
    Path(name): Path<String>,
    Query(query): Query<Params>,
    request: Request,
) -> Result<Response, Error> {
    submit(
        &panel,
        browser,
        &authority,
        rate,
        &name,
        &query,
        (request, false),
    )
    .await
}

pub(super) async fn insert<A: AccountStateReader + 'static>(
    Extension(panel): Extension<Arc<BrowserState<A>>>,
    browser: Browser,
    Extension(authority): Extension<MutationAuthorization>,
    rate: RateLimit,
    Path(name): Path<String>,
    Query(query): Query<Params>,
    request: Request,
) -> Result<Response, Error> {
    submit(
        &panel,
        browser,
        &authority,
        rate,
        &name,
        &query,
        (request, true),
    )
    .await
}

pub(super) async fn confirm<A: AccountStateReader + 'static>(
    Extension(panel): Extension<Arc<BrowserState<A>>>,
    (Extension(context), Extension(session), Extension(mode)): Browser,
    Extension(authority): Extension<MutationAuthorization>,
    rate: RateLimit,
    Query(query): Query<Params>,
    request: Request,
) -> Result<Response, Error> {
    let lang = language(query.get("lang").map(String::as_str), request.headers());
    let mut page = Page::prepare(&panel, context, &session, mode, lang).await?;
    if !page.may_manage {
        return Err(Error::Denied);
    }
    if let Some(response) = quota(rate, context, lang).await {
        return Ok(response);
    }
    let Form(mut form) = match Form::<Params>::from_request(request, &()).await {
        Ok(form) => form,
        Err(error) => return Ok(error.into_response()),
    };
    let password = form
        .remove("current_password")
        .ok_or(Error::Invalid("confirmation-refused"))?;
    let proof = context.session_proof.ok_or(Error::Denied)?;
    let password = credentials::prove_password(&panel.pool, &proof.session_hash, password).await?;
    let mut tx = panel.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
    let Some((actor, hash)) = credentials::authenticated(&mut tx, &proof.session_hash).await?
    else {
        return Err(Error::Denied);
    };
    if actor != context.account {
        return Err(Error::Denied);
    }
    let confirmed = credentials::verify_sudo(
        &panel.pool,
        &mut tx,
        actor,
        &password,
        &hash,
        form.get("totp").map(String::as_str),
        false,
    )
    .await?;
    write::authorize(&mut tx, &authority, context).await?;
    if confirmed.is_none() {
        tx.rollback().await?;
        page.notice = Some(page.t("confirmation-refused"));
        return Ok(page.respond(StatusCode::UNPROCESSABLE_ENTITY));
    }
    let location = if let Some(name) = form.get("table") {
        let table = catalog::table(&mut tx, name, panel.reviewed).await?;
        table_path(&table.name)
    } else {
        PATH.into()
    };
    let until = credentials::record_sudo_confirmation(&mut tx, actor).await?;
    let rotation = session::rotate_in_transaction(&session, &mut tx, until).await?;
    tx.commit().await?;
    session::apply_rotation(&session, rotation).await;
    Ok(Redirect::to(&format!("{location}?lang={lang}")).into_response())
}
