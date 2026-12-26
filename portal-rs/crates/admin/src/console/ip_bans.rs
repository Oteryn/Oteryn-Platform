//! Staff page for IP bans: the list with what the game confirmed, and the forms to
//! issue, change and lift one. The address, the note and the deciding staff member
//! are shown only here, and only to staff who may change a ban.
use super::{commands, locale, text};
use crate::{
    control::controls::{Refusal, http::enforcement_step_up},
    ip_bans::{
        Error, REASONS, Settings,
        store::{self, Change, Listed, MAX_DAYS, MAX_NOTE, PAGE_SIZE, Terms},
    },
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
use oteryn_identity::mfa::Mfa;
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

const ROUTE: &str = "/{lang}/admin/console/ip-bans";
const STEP_UP_ROUTE: &str = "/{lang}/admin/console/ip-bans/step-up";

#[derive(Clone)]
struct Panel {
    pool: PgPool,
    settings: Settings,
    authority: Authorizer<web::PortalIdentity>,
    mfa: Option<Mfa>,
}

pub(crate) fn router(
    pool: PgPool,
    settings: Settings,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let guarded = web::configured_guard_from(
        routes(pool.clone(), settings, lookup),
        pool,
        Permission::GameSanctionRead,
        lookup,
    )?;
    Ok(guarded.route_layer(axum::middleware::from_fn(locale::response_language)))
}

/// The page without its staff guard; [`router`] is the only production mount.
pub(crate) fn routes(
    pool: PgPool,
    settings: Settings,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Router {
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
            settings,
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
        Error::Denied => "ip-ban-denied",
        Error::StepUp => "ip-ban-step-up-required",
        Error::Address => "ip-ban-address-invalid",
        Error::Days => "ip-ban-days-invalid",
        Error::Reason => "ip-ban-reason-invalid",
        Error::Note => "ip-ban-note-invalid",
        Error::Duplicate => "ip-ban-duplicate",
        Error::NotHeld => "ip-ban-not-held",
        Error::Conflict => "ip-ban-conflict",
        Error::NotFound => "ip-ban-not-found",
        Error::Unavailable => "ip-ban-unavailable",
    };
    locale::error_page(lang, error.status(), text(lang, key))
}

impl Panel {
    /// Changing a ban needs more than seeing the list.
    async fn may_change(&self, context: CheckContext) -> Result<(), Error> {
        Ok(self
            .authority
            .check(context, Permission::GameSanctionBan)
            .await?)
    }
}

struct Private {
    address: String,
    note: String,
    staff: Uuid,
}

struct Row {
    id: Uuid,
    private: Option<Private>,
    state: String,
    server: String,
    from: String,
    until: String,
    reason: String,
    revision: i64,
    replaceable: bool,
    revocable: bool,
}

#[derive(Template)]
#[template(
    path = "admin/ip_bans.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    rows: Vec<Row>,
    reasons: Vec<(u16, String)>,
    next: Option<Uuid>,
    may_change: bool,
    stepped_up: bool,
    max_days: i64,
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

fn row(lang: &str, ban: Listed, may_change: bool) -> Row {
    let state = match ban.state.as_str() {
        "ACTIVE" if ban.running => "ip-ban-state-active",
        "REVOKED" => "ip-ban-state-revoked",
        _ => "ip-ban-state-expired",
    };
    // Only a result of the newest command says what the game does now.
    let server = match (ban.published, ban.result_state.as_deref()) {
        (true, Some("APPLIED" | "REPLACED" | "REVOKED" | "EXPIRED")) => {
            text(lang, "ip-ban-server-confirmed")
        }
        (true, Some("REJECTED")) => format!(
            "{} ({})",
            text(lang, "ip-ban-server-refused"),
            ban.result_code.as_deref().unwrap_or_default()
        ),
        _ => text(lang, "ip-ban-server-waiting"),
    };
    Row {
        id: ban.sanction_stream_id,
        state: text(lang, state),
        server,
        from: moment(lang, ban.effective_at_ms),
        until: moment(lang, ban.expires_at_ms),
        reason: REASONS
            .iter()
            .find(|(code, _)| i32::from(*code) == ban.reason_code)
            .map_or_else(|| ban.reason_code.to_string(), |(_, key)| text(lang, key)),
        revision: ban.decision_revision,
        replaceable: ban.running,
        revocable: ban.state == "ACTIVE" || ban.end_refused,
        private: may_change.then_some(Private {
            address: ban.source_address,
            note: ban.note,
            staff: ban.decided_by,
        }),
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
    let bans = store::list(&panel.pool, before).await?;
    let mut tx = panel.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let stepped_up = enforcement_step_up::current_timestamp(&mut tx, context)
        .await?
        .is_some();
    tx.commit().await?;
    commands::view_audit(&panel.pool, context, "console.ip_bans.viewed", "ip-bans")
        .await
        .map_err(|_| Error::Unavailable)?;
    let full = i64::try_from(bans.len()).is_ok_and(|count| count >= PAGE_SIZE);
    let next = bans
        .last()
        .filter(|_| full)
        .map(|last| last.sanction_stream_id);
    Ok(Page {
        lang,
        rows: bans
            .into_iter()
            .map(|ban| row(lang, ban, may_change))
            .collect(),
        reasons: REASONS
            .iter()
            .map(|(code, key)| (*code, text(lang, key)))
            .collect(),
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
struct BanForm {
    action: String,
    reason_code: u16,
    note: String,
    /// `issue` only.
    #[serde(default)]
    address: String,
    /// `issue` and `replace`.
    days: Option<i64>,
    /// `replace` and `revoke`: the ban and the revision that was shown.
    ban: Option<Uuid>,
    revision: Option<i64>,
}

async fn submit(
    State(panel): State<Panel>,
    Path(lang): Path<String>,
    Extension(context): Extension<CheckContext>,
    Form(form): Form<BanForm>,
) -> Result<Response, StatusCode> {
    let lang = language(&lang)?;
    let result: Result<(), Error> = async {
        let (pool, authority) = (&panel.pool, &panel.authority);
        let terms = || -> Result<Terms<'_>, Error> {
            Ok(Terms {
                days: form.days.ok_or(Error::Days)?,
                reason_code: form.reason_code,
                note: &form.note,
            })
        };
        let change = match form.action.as_str() {
            "issue" => {
                return store::issue(
                    pool,
                    authority,
                    context,
                    panel.settings,
                    &form.address,
                    terms()?,
                )
                .await
                .map(drop);
            }
            "replace" => Change::Replace(terms()?),
            "revoke" => Change::Revoke {
                reason_code: form.reason_code,
                note: &form.note,
            },
            _ => return Err(Error::NotFound),
        };
        let target = form.ban.zip(form.revision).ok_or(Error::NotFound)?;
        store::change(pool, authority, context, panel.settings, target, change).await
    }
    .await;
    Ok(match result {
        Ok(()) => Redirect::to(&format!("/{lang}/admin/console/ip-bans")).into_response(),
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
            Ok(()) => Redirect::to(&format!("/{lang}/admin/console/ip-bans")).into_response(),
            Err(Refusal::RateLimited) => locale::error_page(
                lang,
                StatusCode::TOO_MANY_REQUESTS,
                text(lang, "ip-ban-step-up-limited"),
            ),
            Err(Refusal::Denied | Refusal::InvalidInput) => locale::error_page(
                lang,
                StatusCode::FORBIDDEN,
                text(lang, "ip-ban-step-up-refused"),
            ),
            Err(_) => refusal(lang, Error::Unavailable),
        },
    )
}
