use askama::Template;
use axum::{
    Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_web::session::{SessionLayer, signed_in_session};
use serde::Deserialize;
use sqlx::PgPool;

use crate::{
    entitlement_config::EntitlementLedgerFlags,
    entitlement_read::{AccountHistoryEntry, CurrentRight, EntitlementRead, ReadError},
};

const PAGE_SIZE: u32 = 25;
const MAX_PAGE: u32 = 10_000;

pub fn mount(pool: PgPool) -> Router {
    routes(
        pool,
        EntitlementLedgerFlags::from_lookup(|name| std::env::var(name).ok()),
    )
}

fn routes(pool: PgPool, flags: EntitlementLedgerFlags) -> Router {
    if !flags.enabled() {
        return Router::new();
    }
    let sessions = SessionLayer::new(pool.clone());
    Router::new()
        .route("/{lang}/shop/entitlements", get(page))
        .layer(middleware::from_fn(crate::web::private))
        .with_state(App {
            pool,
            sessions,
            flags,
        })
}

#[derive(Clone)]
struct App {
    pool: PgPool,
    sessions: SessionLayer,
    flags: EntitlementLedgerFlags,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Paging {
    rights: Option<u32>,
    history: Option<u32>,
}

struct Page<T> {
    rows: Vec<T>,
    number: u32,
    previous: Option<u32>,
    next: Option<u32>,
}

impl<T> Page<T> {
    fn new(mut rows: Vec<T>, number: u32) -> Self {
        let has_more = rows.len() > PAGE_SIZE as usize;
        rows.truncate(PAGE_SIZE as usize);
        Self {
            rows,
            number,
            previous: (number > 1).then(|| number - 1),
            next: (has_more && number < MAX_PAGE).then(|| number + 1),
        }
    }
}

struct Ledger {
    rights: Page<CurrentRight>,
    history: Page<AccountHistoryEntry>,
}

#[derive(Template)]
#[template(path = "store/entitlements/index.html", config = "src/web_askama.toml")]
struct EntitlementsPage {
    lang: &'static str,
    messages: FluentBundle<FluentResource>,
    ledger: Option<Ledger>,
}

impl EntitlementsPage {
    fn new(lang: &'static str, ledger: Option<Ledger>) -> Option<Self> {
        let source = if lang == "pl" {
            include_str!("../../../templates/store/entitlements/pl.ftl")
        } else {
            include_str!("../../../templates/store/entitlements/en.ftl")
        };
        let mut messages = FluentBundle::new(vec![lang.parse().ok()?]);
        messages
            .add_resource(FluentResource::try_new(source.to_owned()).ok()?)
            .ok()?;
        Some(Self {
            lang,
            messages,
            ledger,
        })
    }

    fn text(&self, key: &str) -> String {
        self.messages
            .get_message(key)
            .and_then(|message| message.value())
            .map(|value| {
                self.messages
                    .format_pattern(value, None, &mut Vec::new())
                    .into_owned()
            })
            .unwrap_or_default()
    }
}

async fn page(
    State(app): State<App>,
    Path(lang): Path<String>,
    headers: HeaderMap,
    paging: Result<Query<Paging>, QueryRejection>,
) -> Response {
    let lang = match lang.as_str() {
        "pl" => "pl",
        "en" => "en",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };

    let (status, ledger) = match read_page(&app, &headers, paging).await {
        Ok(Ok(ledger)) => (StatusCode::OK, Some(ledger)),
        Ok(Err(StatusCode::SEE_OTHER)) => {
            return Redirect::to(&format!("/{lang}/login")).into_response();
        }
        Ok(Err(status)) => return status.into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, None),
    };
    let Some(page) = EntitlementsPage::new(lang, ledger) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = oteryn_web::render(&page);
    if response.status() == StatusCode::OK {
        *response.status_mut() = status;
        if status == StatusCode::SERVICE_UNAVAILABLE {
            response
                .extensions_mut()
                .insert(oteryn_ui::RefusalMessage(page.text("unavailable")));
        }
    }
    response
}

async fn read_page(
    app: &App,
    headers: &HeaderMap,
    paging: Result<Query<Paging>, QueryRejection>,
) -> Result<Result<Ledger, StatusCode>, ReadError> {
    let mut tx = app
        .pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(ReadError::Database)?;
    oteryn_db::mutation_budget(&mut tx)
        .await
        .map_err(ReadError::Database)?;

    let session = match signed_in_session(&app.sessions, &mut tx, headers).await {
        Ok(session) => session,
        Err(sqlx::Error::Protocol(message)) if message == "invalid session cookie" => {
            return Ok(Err(StatusCode::BAD_REQUEST));
        }
        Err(error) => return Err(ReadError::Database(error)),
    };
    let Some(session) = session else {
        return Ok(Err(StatusCode::SEE_OTHER));
    };
    let Some(owner) = session.account_id().await else {
        return Ok(Err(StatusCode::SEE_OTHER));
    };
    let active: bool = sqlx::query_scalar("SELECT status = 'active' FROM accounts WHERE id = $1")
        .bind(owner)
        .fetch_one(&mut *tx)
        .await
        .map_err(ReadError::Database)?;
    if !active {
        return Ok(Err(StatusCode::FORBIDDEN));
    }

    let Ok(Query(paging)) = paging else {
        return Ok(Err(StatusCode::BAD_REQUEST));
    };
    let rights = paging.rights.unwrap_or(1);
    let history = paging.history.unwrap_or(1);
    if !(1..=MAX_PAGE).contains(&rights) || !(1..=MAX_PAGE).contains(&history) {
        return Ok(Err(StatusCode::BAD_REQUEST));
    }

    let read = EntitlementRead::new(app.flags);
    let rights_rows = read
        .current_rights(&mut tx, owner, (rights - 1) * PAGE_SIZE, PAGE_SIZE + 1)
        .await?;
    let history_rows = read
        .account_history(&mut tx, owner, (history - 1) * PAGE_SIZE, PAGE_SIZE + 1)
        .await?;
    tx.commit().await.map_err(ReadError::Database)?;
    Ok(Ok(Ledger {
        rights: Page::new(rights_rows, rights),
        history: Page::new(history_rows, history),
    }))
}

#[cfg(test)]
#[path = "web_entitlements_tests.rs"]
mod tests;
