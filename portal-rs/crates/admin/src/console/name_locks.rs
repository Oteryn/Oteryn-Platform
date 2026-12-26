//! Staff page for name locks: the list of Platform decisions, and the forms to lock a
//! name and to lift a lock.
use super::{commands, locale, text};
use crate::{
    control::controls::{Refusal, http::enforcement_step_up},
    name_locks::{self, Error, LIFT_REASONS, LOCK_REASONS, Listed, MAX_DAYS, MAX_NOTE, PAGE_SIZE},
    rbac::{self, Authorizer, CheckContext, GamePermissionFlags, Permission},
    web,
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_characters::services::namelock::REASONS;
use oteryn_identity::mfa::Mfa;
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

const ROUTE: &str = "/{lang}/admin/console/name-locks";
const STEP_UP_ROUTE: &str = "/{lang}/admin/console/name-locks/step-up";

#[derive(Clone)]
struct Panel {
    pool: PgPool,
    authority: Authorizer<web::PortalIdentity>,
    mfa: Option<Mfa>,
}

pub(crate) fn router(
    pool: PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let guarded = web::configured_guard_from(
        routes(pool.clone(), lookup),
        pool,
        Permission::GameSanctionRead,
        lookup,
    )?;
    Ok(guarded.route_layer(axum::middleware::from_fn(locale::response_language)))
}

/// The page without its staff guard; [`router`] is the only production mount.
pub(crate) fn routes(pool: PgPool, lookup: &dyn Fn(&str) -> Option<String>) -> Router {
    let authority = Authorizer::new(
        pool.clone(),
        web::PortalIdentity::configured_from(pool.clone(), lookup),
    )
    .with_game_flags(GamePermissionFlags {
        enabled: true,
        deploy: false,
    });
    let mfa = Mfa::configured_from(pool.clone(), lookup).ok();
    Router::new()
        .route(ROUTE, get(index).post(submit))
        .route(STEP_UP_ROUTE, post(step_up))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(Panel {
            pool,
            authority,
            mfa,
        })
}

fn language(value: &str) -> Result<&'static str, StatusCode> {
    match value {
        "en" => Ok("en"),
        "pl" => Ok("pl"),
        _ => Err(StatusCode::NOT_FOUND),
    }
}

fn refusal(lang: &'static str, error: Error) -> Response {
    let key = match error {
        Error::Denied => "name-lock-denied",
        Error::StepUp => "name-lock-step-up-required",
        Error::Character => "name-lock-character-invalid",
        Error::Days => "name-lock-days-invalid",
        Error::Reason => "name-lock-reason-invalid",
        Error::Note => "name-lock-note-invalid",
        Error::Duplicate => "name-lock-duplicate",
        Error::Conflict => "name-lock-conflict",
        Error::NotFound => "name-lock-not-found",
        Error::Unavailable => "name-lock-unavailable",
    };
    locale::error_page(lang, error.status(), text(lang, key))
}

impl Panel {
    /// Changing a lock needs more than seeing the list.
    async fn may_change(&self, context: CheckContext) -> Result<(), Error> {
        Ok(self
            .authority
            .check(context, Permission::GameSanctionBan)
            .await?)
    }
}

struct Row {
    id: Uuid,
    name: String,
    character: Uuid,
    state: String,
    until: String,
    decided: String,
    reason: String,
    note: String,
    staff: String,
    revision: i64,
    running: bool,
}

#[derive(Template)]
#[template(
    path = "admin/name_locks.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    rows: Vec<Row>,
    lock_reasons: Vec<(&'static str, String)>,
    lift_reasons: Vec<(&'static str, String)>,
    next: Option<Uuid>,
    may_change: bool,
    stepped_up: bool,
    max_days: i32,
    max_note: usize,
    csrf: String,
}
impl Page {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

fn moment(lang: &str, at_ms: i64) -> String {
    OffsetDateTime::from_unix_timestamp(at_ms / 1000)
        .map(|at| locale::date(lang, at))
        .unwrap_or_default()
}

/// The text of a stored reason number. Only a rename is not a staff choice.
fn reason(lang: &str, number: i32) -> String {
    let code = REASONS
        .iter()
        .find(|(stored, _)| i32::from(*stored) == number)
        .map(|(_, code)| *code);
    let key = LOCK_REASONS
        .iter()
        .chain(LIFT_REASONS)
        .find(|(choice, _)| Some(*choice) == code)
        .map_or("name-lock-reason-renamed", |(_, key)| *key);
    text(lang, key)
}

fn choices(lang: &str, reasons: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    reasons
        .iter()
        .map(|(code, key)| (*code, text(lang, key)))
        .collect()
}

fn row(lang: &str, lock: Listed) -> Row {
    let state = match lock.state.as_str() {
        "ACTIVE" if lock.running => "name-lock-state-active",
        "ACTIVE" => "name-lock-state-ended",
        _ => "name-lock-state-lifted",
    };
    Row {
        id: lock.stream_id,
        name: lock.locked_name,
        character: lock.character_id,
        state: text(lang, state),
        until: lock.expires_at_ms.map_or_else(
            || text(lang, "name-lock-until-lifted"),
            |at| moment(lang, at),
        ),
        decided: moment(lang, lock.decided_at_ms),
        reason: reason(lang, lock.reason_code),
        note: lock.note.unwrap_or_default(),
        staff: lock.decided_by.map_or_else(
            || text(lang, "name-lock-staff-none"),
            |staff| staff.to_string(),
        ),
        revision: lock.decision_revision,
        running: lock.running,
    }
}

async fn load(
    panel: &Panel,
    lang: &'static str,
    context: CheckContext,
    session: &BrowserSession,
    before: Option<Uuid>,
) -> Result<Page, Error> {
    panel
        .authority
        .check(context, Permission::GameSanctionRead)
        .await?;
    let may_change = match panel.may_change(context).await {
        Ok(()) => true,
        Err(Error::Denied) => false,
        Err(error) => return Err(error),
    };
    let locks = name_locks::list(&panel.pool, before).await?;
    let mut tx = panel.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let stepped_up = enforcement_step_up::current_timestamp(&mut tx, context)
        .await?
        .is_some();
    tx.commit().await?;
    commands::view_audit(
        &panel.pool,
        context,
        "console.name_locks.viewed",
        "name-locks",
    )
    .await
    .map_err(|_| Error::Unavailable)?;
    let full = i64::try_from(locks.len()).is_ok_and(|count| count >= PAGE_SIZE);
    let next = locks.last().filter(|_| full).map(|last| last.stream_id);
    Ok(Page {
        lang,
        rows: locks.into_iter().map(|lock| row(lang, lock)).collect(),
        lock_reasons: choices(lang, LOCK_REASONS),
        lift_reasons: choices(lang, LIFT_REASONS),
        next,
        may_change,
        stepped_up,
        max_days: MAX_DAYS,
        max_note: MAX_NOTE,
        csrf: session.csrf_token().await.map_err(|_| Error::Unavailable)?,
    })
}

#[derive(Deserialize)]
struct Older {
    before: Option<Uuid>,
}

async fn index(
    State(panel): State<Panel>,
    Path(lang): Path<String>,
    Query(older): Query<Older>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    let lang = language(&lang)?;
    let mut response = match load(&panel, lang, context, &session, older.before).await {
        Ok(page) => oteryn_web::render(&page),
        Err(error) => refusal(lang, error),
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, private"),
    );
    Ok(response)
}

#[derive(Deserialize)]
struct LockForm {
    action: String,
    reason: String,
    note: String,
    /// `issue` only: the current name or the ID, and the length; an empty length
    /// means until the lock is lifted.
    #[serde(default)]
    character: String,
    #[serde(default)]
    days: String,
    /// `lift` only: the lock and the revision that was shown.
    lock: Option<Uuid>,
    revision: Option<i64>,
}

async fn submit(
    State(panel): State<Panel>,
    Path(lang): Path<String>,
    Extension(context): Extension<CheckContext>,
    Form(form): Form<LockForm>,
) -> Result<Response, StatusCode> {
    let lang = language(&lang)?;
    let result: Result<(), Error> = async {
        let (pool, authority) = (&panel.pool, &panel.authority);
        match form.action.as_str() {
            "issue" => {
                let days = match form.days.trim() {
                    "" => None,
                    days => Some(days.parse().map_err(|_| Error::Days)?),
                };
                let terms = (form.reason.as_str(), days, form.note.as_str());
                name_locks::issue(pool, authority, context, &form.character, terms)
                    .await
                    .map(drop)
            }
            "lift" => {
                let target = form.lock.zip(form.revision).ok_or(Error::NotFound)?;
                name_locks::lift(pool, authority, context, target, (&form.reason, &form.note)).await
            }
            _ => Err(Error::NotFound),
        }
    }
    .await;
    Ok(match result {
        Ok(()) => Redirect::to(&format!("/{lang}/admin/console/name-locks")).into_response(),
        Err(error) => refusal(lang, error),
    })
}

#[derive(Deserialize)]
struct StepUpForm {
    code: String,
}

async fn step_up(
    State(panel): State<Panel>,
    Path(lang): Path<String>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Form(form): Form<StepUpForm>,
) -> Result<Response, StatusCode> {
    let lang = language(&lang)?;
    if let Err(error) = panel.may_change(context).await {
        return Ok(refusal(lang, error));
    }
    let Some(mfa) = panel.mfa.clone() else {
        return Ok(refusal(lang, Error::Unavailable));
    };
    Ok(
        match enforcement_step_up::verify_with_mfa(&panel.pool, mfa, &session, &form.code).await {
            Ok(()) => Redirect::to(&format!("/{lang}/admin/console/name-locks")).into_response(),
            Err(Refusal::RateLimited) => locale::error_page(
                lang,
                StatusCode::TOO_MANY_REQUESTS,
                text(lang, "name-lock-step-up-limited"),
            ),
            Err(Refusal::Denied | Refusal::InvalidInput) => locale::error_page(
                lang,
                StatusCode::FORBIDDEN,
                text(lang, "name-lock-step-up-refused"),
            ),
            Err(_) => refusal(lang, Error::Unavailable),
        },
    )
}
