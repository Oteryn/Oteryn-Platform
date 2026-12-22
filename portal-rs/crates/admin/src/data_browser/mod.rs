use crate::{
    rbac::{self, AccountStateReader, Authorizer, CheckContext, Permission},
    web::{Panel, StaffSession},
};
use axum::{
    Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use sqlx::{PgExecutor, PgPool};
use std::sync::Arc;
use uuid::Uuid;

mod catalog;
mod http;
mod sql;
mod write;

const PATH: &str = "/admin/data";
const WRITE_PERMISSIONS: &[Permission] = &[
    Permission::Access,
    Permission::ViewDataBrowser,
    Permission::ManageDataBrowser,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    Read,
    Write,
}

impl Mode {
    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("read") => Self::Read,
            Some("write") => Self::Write,
            _ => Self::Off,
        }
    }
}

fn configured_mode() -> Mode {
    Mode::parse(std::env::var(crate::web::DATA_BROWSER_FLAG).as_deref().ok())
}

pub(crate) fn configured<I: StaffSession, A: AccountStateReader + 'static>(
    panel: &Panel<I, A>,
) -> Router<Arc<Panel<I, A>>> {
    let mode = configured_mode();
    let pool = panel.pool.clone();
    let auth = panel.auth.clone();
    // Tests supply their own list for fixture tables.
    routes(mode, pool, auth, catalog::reviewed)
}

fn routes<S: Clone + Send + Sync + 'static, A: AccountStateReader + 'static>(
    mode: Mode,
    pool: PgPool,
    auth: Arc<Authorizer<A>>,
    reviewed: catalog::Reviewed,
) -> Router<S> {
    if mode == Mode::Off {
        return Router::new();
    }
    Router::new()
        .route(PATH, get(http::index::<A>).post(http::confirm::<A>))
        .route("/admin/data/{table}", get(http::browse::<A>))
        .route(
            "/admin/data/{table}/row",
            get(http::record::<A>).post(http::change_row::<A>),
        )
        .route(
            "/admin/data/{table}/insert",
            get(http::new_row::<A>).post(http::insert::<A>),
        )
        .layer(axum::Extension(mode))
        .layer(axum::Extension(Arc::new(BrowserState {
            pool,
            auth,
            reviewed,
        })))
}

struct BrowserState<A> {
    pool: PgPool,
    auth: Arc<Authorizer<A>>,
    reviewed: catalog::Reviewed,
}

pub(crate) async fn navigation<A: AccountStateReader>(
    auth: &Authorizer<A>,
    context: CheckContext,
    lang: &str,
) -> Result<Option<(&'static str, String)>, rbac::Error> {
    if configured_mode() == Mode::Off {
        return Ok(None);
    }
    match auth.check(context, Permission::ViewDataBrowser).await {
        Ok(()) => Ok(Some((
            if lang == "en" {
                "/admin/data?lang=en"
            } else {
                "/admin/data?lang=pl"
            },
            http::text(lang, "title"),
        ))),
        Err(rbac::Error::Denied) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn platform_grant(
    db: impl PgExecutor<'_>,
    account: Uuid,
    permission: Permission,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM account_roles ar
         JOIN roles r ON r.id = ar.role_id
         JOIN role_permissions rp ON rp.role_id = r.id
         WHERE ar.account_id = $1 AND rp.permission = $2 AND r.built_in AND r.key = 'platform_admin')",
    )
    .bind(account)
    .bind(permission.as_str())
    .fetch_one(db)
    .await
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("not found")]
    NotFound,
    #[error("data browser access denied")]
    Denied,
    #[error("recent password confirmation required")]
    ConfirmationRequired,
    #[error("row changed")]
    Stale,
    #[error("invalid data browser input")]
    Invalid(&'static str),
    #[error("invalid database value")]
    FormDatabase(String),
    #[error(transparent)]
    Storage(#[from] sqlx::Error),
    #[error(transparent)]
    Authorization(#[from] rbac::Error),
}

impl Error {
    fn form_database(error: sqlx::Error) -> Self {
        if let Some(db) = error.as_database_error()
            && db.code().is_some_and(|code| {
                code.starts_with("22")
                    || code.starts_with("23")
                    || matches!(code.as_ref(), "42804" | "42846")
            })
        {
            // PostgreSQL DETAIL can contain the complete row, including masked columns.
            return Self::FormDatabase(db.message().to_owned());
        }
        Self::Storage(error)
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Denied
            | Self::ConfirmationRequired
            | Self::Authorization(rbac::Error::Denied) => StatusCode::FORBIDDEN,
            Self::Stale => StatusCode::CONFLICT,
            Self::Invalid(_) | Self::FormDatabase(_) => StatusCode::UNPROCESSABLE_ENTITY,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        }
        .into_response()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "postgres.rs"]
mod postgres;
