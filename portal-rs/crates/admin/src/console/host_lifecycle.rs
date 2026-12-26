//! Staff page for the game host: last reported state, `status`, `start`, the
//! approval and confirmation of a previewed `stop` or `restart`, and history.
use super::{commands, locale, text};
use crate::{
    control::controls::{Refusal, http::enforcement_step_up},
    host_lifecycle::{
        Error,
        config::Config,
        store::{self, Overview},
        wire::Action,
    },
    rbac::{self, Authorizer, CheckContext, Permission},
    web,
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_identity::mfa::Mfa;
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sqlx::PgPool;
use time::OffsetDateTime;

const ROUTE: &str = "/{lang}/admin/console/host";
const STEP_UP_ROUTE: &str = "/{lang}/admin/console/host/step-up";

#[derive(Clone)]
struct Panel {
    pool: PgPool,
    config: Config,
    authority: Authorizer<web::PortalIdentity>,
    mfa: Option<Mfa>,
}

pub(crate) fn router(
    pool: PgPool,
    config: Config,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let guarded = web::configured_guard_from(
        routes(pool.clone(), config, lookup),
        pool,
        Permission::ManageHostLifecycle,
        lookup,
    )?;
    Ok(guarded.route_layer(axum::middleware::from_fn(locale::response_language)))
}

/// The page without its staff guard; [`router`] is the only production mount.
pub(crate) fn routes(
    pool: PgPool,
    config: Config,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Router {
    let authority = Authorizer::new(
        pool.clone(),
        web::PortalIdentity::configured_from(pool.clone(), lookup),
    );
    let mfa = Mfa::configured_from(pool.clone(), lookup).ok();
    Router::new()
        .route(ROUTE, get(index).post(submit))
        .route(STEP_UP_ROUTE, post(step_up))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(Panel {
            pool,
            config,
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

fn refusal(lang: &'static str, error: &Error) -> Response {
    let key = match error {
        Error::Denied => "host-denied",
        Error::StepUp => "host-step-up-required",
        Error::Reason => "host-reason-invalid",
        Error::Confirmation => "host-confirmation-invalid",
        Error::Busy => "host-busy",
        Error::NotWithdrawable => "host-withdraw-refused",
        Error::Unresolved => "host-unresolved",
        Error::DrainReceipt => "host-transition-no-receipt",
        Error::PreviewStale => "host-preview-stale",
        Error::ApprovalMissing => "host-preview-unapproved",
        Error::OwnApproval => "host-preview-own",
        Error::Conflict => "host-preview-approved-before",
        _ => "host-unavailable",
    };
    locale::error_page(lang, error.status(), text(lang, key))
}

impl Panel {
    async fn permitted(&self, context: CheckContext) -> Result<(), Error> {
        self.authority
            .check(context, Permission::ManageHostLifecycle)
            .await
            .map_err(Error::from)
    }
}

struct Row {
    node_id: String,
    at: String,
    verb: String,
    requester: String,
    approver: String,
    reason: String,
    state: String,
    outcome: String,
}

/// The host's current impact preview of a `stop` or `restart`.
struct PreviewView {
    id: String,
    digest: String,
    verb: String,
    reason: String,
    requester: String,
    world: Option<String>,
    sessions: i64,
    revision: String,
    ends: String,
    /// The viewer asked for it, so may confirm but not approve it.
    own: bool,
    approver: Option<String>,
}

#[derive(Template)]
#[template(
    path = "admin/host_lifecycle.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    host_id: String,
    node_id: String,
    observed: Option<(String, i64)>,
    open: bool,
    withdrawable: Option<String>,
    unresolved: bool,
    stepped_up: bool,
    /// Whether `stop` and `restart` are switched on.
    transitions: bool,
    preview: Option<PreviewView>,
    history: Vec<Row>,
    csrf: String,
}
impl Page {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

async fn load(
    panel: &Panel,
    lang: &'static str,
    context: CheckContext,
    session: &BrowserSession,
) -> Result<Page, Error> {
    panel.permitted(context).await?;
    let settings = panel.config.ready().ok_or(Error::Unavailable)?;
    let Overview {
        observed,
        open,
        withdrawable,
        unresolved,
        preview,
        history,
    } = store::overview(&panel.pool, &settings.host_id, &settings.node_id).await?;
    let mut tx = panel.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let stepped_up = enforcement_step_up::current_timestamp(&mut tx, context)
        .await?
        .is_some();
    tx.commit().await?;
    commands::view_audit(
        &panel.pool,
        context,
        "console.host.viewed",
        &settings.host_id,
    )
    .await
    .map_err(|_| Error::Unavailable)?;
    let history = history
        .into_iter()
        .map(|row| Row {
            node_id: row.node_id,
            at: OffsetDateTime::from_unix_timestamp(row.requested_at)
                .map(|at| locale::date(lang, at))
                .unwrap_or_default(),
            verb: if row.dry_run {
                format!(
                    "{} ({})",
                    text(lang, &format!("host-verb-{}", row.verb)),
                    text(lang, "host-preview-mark")
                )
            } else {
                text(lang, &format!("host-verb-{}", row.verb))
            },
            requester: row.requester.to_string(),
            approver: row.approver.map(|id| id.to_string()).unwrap_or_default(),
            reason: row.reason,
            state: text(lang, &format!("host-command-{}", row.state)),
            outcome: match (row.status, row.error) {
                (Some(status), Some(error)) => {
                    format!("{} ({error})", text(lang, &format!("host-result-{status}")))
                }
                (Some(status), None) => text(lang, &format!("host-result-{status}")),
                (None, _) => text(lang, "host-result-none"),
            },
        })
        .collect();
    let preview = preview
        .filter(|_| settings.transitions)
        .map(|preview| PreviewView {
            verb: text(lang, &format!("host-verb-{}", preview.verb)),
            own: preview.requester == context.account,
            requester: preview.requester.to_string(),
            approver: preview.approver.map(|id| id.to_string()),
            ends: OffsetDateTime::from_unix_timestamp(preview.expires_at)
                .map(|at| locale::date(lang, at))
                .unwrap_or_default(),
            id: preview.command_id,
            digest: preview.digest,
            reason: preview.reason,
            world: preview.affected_world_id,
            sessions: preview.active_sessions,
            revision: preview.expected_revision,
        });
    Ok(Page {
        lang,
        transitions: settings.transitions,
        preview,
        host_id: settings.host_id.clone(),
        node_id: settings.node_id.clone(),
        observed: observed.map(|(state, age)| (text(lang, &format!("host-state-{state}")), age)),
        open,
        withdrawable,
        unresolved,
        stepped_up,
        history,
        csrf: session.csrf_token().await.map_err(|_| Error::Unavailable)?,
    })
}

async fn index(
    State(panel): State<Panel>,
    Path(lang): Path<String>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    let lang = language(&lang)?;
    Ok(match load(&panel, lang, context, &session).await {
        Ok(page) => oteryn_web::render(&page),
        Err(error) => refusal(lang, &error),
    })
}

#[derive(Deserialize)]
struct CommandForm {
    verb: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    confirmation: Option<String>,
    /// Sent only by the `withdraw` form.
    #[serde(default)]
    command_id: Option<String>,
    /// Sent only by the `approve` and `execute` forms: the preview that was shown.
    #[serde(default)]
    preview_id: Option<String>,
    #[serde(default)]
    preview_digest: Option<String>,
}
impl CommandForm {
    fn preview(&self) -> Result<(&str, &str), Error> {
        self.preview_id
            .as_deref()
            .zip(self.preview_digest.as_deref())
            .ok_or(Error::Malformed)
    }
}

async fn submit(
    State(panel): State<Panel>,
    Path(lang): Path<String>,
    Extension(context): Extension<CheckContext>,
    Form(form): Form<CommandForm>,
) -> Result<Response, StatusCode> {
    let lang = language(&lang)?;
    let result: Result<(), Error> = async {
        panel.permitted(context).await?;
        let settings = panel.config.ready().ok_or(Error::Unavailable)?;
        let (pool, authority) = (&panel.pool, &panel.authority);
        match form.verb.as_str() {
            "withdraw" => {
                let command_id = form.command_id.as_deref().ok_or(Error::Malformed)?;
                return store::withdraw(pool, authority, context, settings, command_id).await;
            }
            "approve" => {
                let (id, digest) = form.preview()?;
                return store::approve(pool, authority, context, settings, id, digest).await;
            }
            "execute" => {
                let (preview_id, digest) = form.preview()?;
                let execution = store::Execution {
                    preview_id,
                    digest,
                    confirmation: form.confirmation.as_deref(),
                };
                return store::execute(pool, authority, context, settings, execution)
                    .await
                    .map(drop);
            }
            // The game proves a drained and saved node with the digest of its own
            // receipt, and no contract brings that digest here yet. It is never
            // taken from a form.
            "stop" | "restart" if settings.transitions => return Err(Error::DrainReceipt),
            _ => {}
        }
        let action = Action::parse(&form.verb).ok_or(Error::Malformed)?;
        store::request(
            pool,
            authority,
            context,
            settings,
            store::Request {
                action,
                reason: &form.reason,
                confirmation: form.confirmation.as_deref(),
            },
        )
        .await
        .map(drop)
    }
    .await;
    Ok(match result {
        Ok(_) => Redirect::to(&format!("/{lang}/admin/console/host")).into_response(),
        Err(error) => refusal(lang, &error),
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
    if let Err(error) = panel.permitted(context).await {
        return Ok(refusal(lang, &error));
    }
    // No code is accepted, or spent, for a facility that cannot act.
    let Some(mfa) = panel.config.ready().and(panel.mfa.clone()) else {
        return Ok(refusal(lang, &Error::Unavailable));
    };
    Ok(
        match enforcement_step_up::verify_with_mfa(&panel.pool, mfa, &session, &form.code).await {
            Ok(()) => Redirect::to(&format!("/{lang}/admin/console/host")).into_response(),
            Err(Refusal::RateLimited) => locale::error_page(
                lang,
                StatusCode::TOO_MANY_REQUESTS,
                text(lang, "host-step-up-limited"),
            ),
            Err(Refusal::Denied | Refusal::InvalidInput) => locale::error_page(
                lang,
                StatusCode::FORBIDDEN,
                text(lang, "host-step-up-refused"),
            ),
            Err(_) => refusal(lang, &Error::Unavailable),
        },
    )
}
