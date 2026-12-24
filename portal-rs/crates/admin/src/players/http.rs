//! SSR routes; always wrapped in the existing staff host/session/CSRF/MFA guard.
use super::*;
use crate::web::{self, PanelConfig, PortalIdentity, StaffSession};
use crate::{rbac::MutationAuthorization, staff_actions};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_identity::{
    email_change::readiness,
    security_revocations::{RecentRevocation, export_available},
    staff_account::Field,
};
use oteryn_web::{register::OnboardingAvailability, session::BrowserSession};
use serde::Deserialize;
use std::sync::Arc;

pub fn configured_router(
    pool: PgPool,
    internal_listener_configured: bool,
) -> Result<Router, Box<dyn std::error::Error>> {
    configured_router_from(
        pool,
        internal_listener_configured,
        &|key| std::env::var(key).ok(),
        |_| readiness::configured_web_origin(|key| std::env::var(key).ok()),
    )
}

/// [`configured_router`] with injectable settings and mail delivery configuration.
pub(crate) fn configured_router_from(
    pool: PgPool,
    internal_listener_configured: bool,
    lookup: &dyn Fn(&str) -> Option<String>,
    delivery_origin: impl FnOnce(PgPool) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let mut flags = flags_from_lookup(lookup);
    flags.game_revocation_export &= internal_listener_configured && export_available(lookup);
    if !flags.players {
        return Ok(Router::new());
    }
    let characters_enabled = flags.characters;
    let mut players = Players::new(
        pool.clone(),
        flags,
        PortalIdentity::configured_from(pool.clone(), lookup),
        IdentityAccounts {
            accounts: oteryn_identity::accounts::Accounts { pool: pool.clone() },
            projection: Some(super::projection::configured(
                pool.clone(),
                characters_enabled,
                lookup,
            )),
        },
    );
    players.edits = edits::Settings::configured(lookup, || delivery_origin(pool.clone()));
    let routes = routes(players);
    // Every handler checks its own permission; the guard admits any staff member
    // so a kick-only moderator reaches the kick view.
    Ok(
        web::configured_guard_from(routes, pool, Permission::Access, lookup)?
            .layer(Extension(oteryn_web::csrf::LocalizedRefusal)),
    )
}
pub(super) fn flags_from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Flags {
    let players = lookup("OTERYN_ADMIN_PLAYERS").as_deref() == Some("true");
    Flags {
        players,
        characters: lookup("OTERYN_ADMIN_PLAYER_CHARACTERS").as_deref() == Some("true"),
        game_revocation_export: export_available(lookup),
        // The staff player flag and release permission gate retained obligations.
        coin_holds: players,
    }
}

pub fn router<A, I, S>(
    pool: PgPool,
    flags: Flags,
    panel: PanelConfig,
    identity: S,
    staff: A,
    accounts: I,
) -> Router
where
    A: AccountStateReader + Clone + 'static,
    I: Accounts,
    S: StaffSession,
{
    let routes = routes(Players::new(pool.clone(), flags, staff.clone(), accounts));
    web::guarded(routes, pool, panel, identity, staff, Permission::Access)
        .layer(Extension(oteryn_web::csrf::LocalizedRefusal))
}
fn routes<A: AccountStateReader + 'static, I: Accounts>(players: Players<A, I>) -> Router {
    Router::new()
        .route("/admin/players", get(search::<A, I>))
        .route(
            "/admin/players/{id}",
            get(detail::<A, I>).post(change::<A, I>),
        )
        .with_state(Arc::new(players))
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Self::RateLimited => {
                return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")])
                    .into_response();
            }
            Self::Conflict => StatusCode::CONFLICT,
            Self::BadInput | Self::TooManyResults => StatusCode::BAD_REQUEST,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Denied | Self::Authorization(crate::rbac::Error::Denied) => StatusCode::FORBIDDEN,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        }
        .into_response()
    }
}
#[derive(Deserialize)]
struct Search {
    q: Option<String>,
    #[serde(default)]
    field: SearchField,
    #[serde(default)]
    r#match: MatchMode,
}
#[derive(Deserialize)]
struct Action {
    action: String,
    #[serde(default)]
    body: String,
    submission: Option<Uuid>,
    #[serde(default)]
    reason: String,
    evidence: Option<Uuid>,
    request: Option<Uuid>,
    hold: Option<Uuid>,
    ticket: Option<Uuid>,
    value: Option<String>,
    character: Option<Uuid>,
    seen: Option<String>,
}
#[derive(Template)]
#[template(path = "page.html", config = "src/players/askama.toml")]
struct Page {
    lang: &'static str,
    audit_label: Option<String>,
    watchlisted: Option<String>,
    integrity_flagged: Option<String>,
    sensitive_history: bool,
    title: String,
    search: String,
    query_label: String,
    query: String,
    search_field: &'static str,
    prefix: bool,
    characters_search: bool,
    feedback: String,
    edit_fields: Vec<EditField>,
    comments: Vec<comment::ProfileComment>,
    edit_target: Option<Uuid>,
    accounts: Vec<Account>,
    account: Option<Account>,
    sessions: Vec<Session>,
    characters: Vec<Character>,
    notes: Vec<String>,
    sessions_label: String,
    characters_label: String,
    notes_label: String,
    unavailable: String,
    sessions_unavailable: bool,
    characters_unavailable: bool,
    csrf: String,
    add_note: String,
    note_submission: Uuid,
    support_reason: String,
    request_email: String,
    email_submission: Uuid,
    email_help: String,
    email_label: String,
    email_pending_label: String,
    save_status: String,
    suspended: String,
    active: String,
    save_flag: String,
    review_flag: String,
    pending_email: bool,
    needs_review: bool,
    email_edit: bool,
    status_edit: bool,
    flag_edit: bool,
    account_status: String,
    logout: String,
    reason: String,
    reset: String,
    approve: String,
    can_approve_reset: bool,
    evidence: String,
    request: String,
    status: String,
    locale: String,
    verified: String,
    yes: String,
    no: String,
    result: String,
    issued_evidence: String,
    coin_hold_label: String,
    release_coin_hold: String,
    coin_debt_label: String,
    /// `Some` when the viewer may release coin purchase holds.
    coin_hold: Option<CoinHold>,
    /// `Some(id)` when the viewer may only kick that account.
    kick_target: Option<String>,
    can_kick: bool,
    kick_request: Uuid,
    revocation_export: Option<bool>,
    game_revocations: Option<Vec<RecentRevocation>>,
}
struct EditField {
    editable: bool,
    key: &'static str,
    label: String,
    value: String,
}
struct CoinHold {
    id: String,
    order: String,
    status: String,
    /// Coins still owed on held reversals; credits pay it first.
    debt: i64,
}
fn language(headers: &HeaderMap) -> &'static str {
    if headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("en"))
    {
        "en"
    } else {
        "pl"
    }
}
fn text(lang: &str, key: &str) -> String {
    let Ok(locale) = lang.parse::<unic_langid::LanguageIdentifier>() else {
        return String::new();
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![locale]);
    let source = if lang == "en" {
        include_str!("en.ftl")
    } else {
        include_str!("pl.ftl")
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
impl Page {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn new(lang: &'static str) -> Self {
        Self {
            audit_label: None,
            watchlisted: None,
            integrity_flagged: None,
            sensitive_history: false,
            lang,
            title: text(lang, "title"),
            search: text(lang, "search"),
            query_label: text(lang, "query"),
            query: String::new(),
            search_field: "auto",
            prefix: false,
            characters_search: false,
            feedback: String::new(),
            edit_fields: Vec::new(),
            comments: Vec::new(),
            edit_target: None,
            accounts: vec![],
            account: None,
            sessions: vec![],
            characters: vec![],
            notes: vec![],
            sessions_label: text(lang, "sessions"),
            characters_label: text(lang, "characters"),
            notes_label: text(lang, "notes"),
            unavailable: text(lang, "unavailable"),
            sessions_unavailable: false,
            characters_unavailable: false,
            csrf: String::new(),
            add_note: text(lang, "add-note"),
            note_submission: Uuid::now_v7(),
            request_email: text(lang, "request-email"),
            email_submission: Uuid::now_v7(),
            email_help: text(lang, "email-help"),
            email_label: text(lang, "new-email"),
            email_pending_label: text(lang, "email-pending"),
            save_status: text(lang, "save-status"),
            suspended: text(lang, "status-suspended"),
            active: text(lang, "status-active"),
            save_flag: text(lang, "save-flag"),
            review_flag: text(lang, "review-flag"),
            pending_email: false,
            needs_review: false,
            email_edit: false,
            status_edit: false,
            flag_edit: false,
            account_status: String::new(),
            support_reason: text(lang, "support-reason"),
            logout: text(lang, "logout"),
            reason: text(lang, "reason"),
            reset: text(lang, "reset"),
            approve: text(lang, "approve"),
            can_approve_reset: false,
            evidence: text(lang, "evidence"),
            request: text(lang, "request"),
            status: text(lang, "status"),
            locale: text(lang, "locale"),
            verified: text(lang, "verified"),
            yes: text(lang, "yes"),
            no: text(lang, "no"),
            result: String::new(),
            issued_evidence: String::new(),
            coin_hold_label: text(lang, "coin-hold"),
            release_coin_hold: text(lang, "coin-hold-release"),
            coin_debt_label: text(lang, "coin-debt"),
            coin_hold: None,
            kick_target: None,
            can_kick: false,
            kick_request: Uuid::now_v7(),
            revocation_export: None,
            game_revocations: None,
        }
    }
}
async fn search<A: AccountStateReader, I: Accounts>(
    State(s): State<Arc<Players<A, I>>>,
    Extension(context): Extension<CheckContext>,
    headers: HeaderMap,
    query: Result<Query<Search>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Error> {
    s.check(context, Permission::ManageSupportTickets).await?;
    let mut page = Page::new(language(&headers));
    page.characters_search = s.flags.characters;
    page.revocation_export = Some(s.flags.game_revocation_export);
    let Ok(Query(query)) = query else {
        page.feedback = page.t("search-invalid");
        return Ok(render_status(&page, StatusCode::BAD_REQUEST));
    };
    page.search_field = query.field.key();
    page.prefix = matches!(query.r#match, MatchMode::Prefix);
    let mut status = StatusCode::OK;
    if let Some(term) = query.q {
        match s.search(context, &term, query.field, query.r#match).await {
            Ok(rows) => {
                if rows.is_empty() {
                    page.feedback = page.t("search-empty");
                }
                page.accounts = rows;
            }
            Err(Error::BadInput) => {
                status = StatusCode::BAD_REQUEST;
                page.feedback = page.t("search-invalid");
            }
            Err(Error::TooManyResults) => {
                status = StatusCode::BAD_REQUEST;
                page.feedback = page.t("search-limit");
            }
            Err(Error::Unavailable) => {
                status = StatusCode::SERVICE_UNAVAILABLE;
                page.feedback = page.t("unavailable");
            }
            Err(error) => return Err(error),
        }
        page.query = term.chars().take(254).collect();
    }
    Ok(render_status(&page, status))
}

fn render_status(page: &Page, status: StatusCode) -> Response {
    let mut response = oteryn_web::render(page);
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}
#[derive(Deserialize)]
struct ResultQuery {
    request: Option<Uuid>,
    coin_hold: Option<String>,
    edited: Option<bool>,
    comment_cleared: Option<bool>,
    evidence: Option<Uuid>,
}
async fn detail<A: AccountStateReader, I: Accounts>(
    State(s): State<Arc<Players<A, I>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    onboarding: Option<Extension<OnboardingAvailability>>,
    headers: HeaderMap,
    Query(query): Query<ResultQuery>,
) -> Result<Response, Error> {
    let mut page = Page::new(language(&headers));
    let mut account = match s.account(context, id).await {
        Ok(account) => account,
        Err(Error::Authorization(crate::rbac::Error::Denied)) => {
            s.kick_view(context, id).await?;
            page.kick_target = Some(id.to_string());
            page.can_kick = true;
            page.csrf = session.csrf_token().await?;
            return Ok(oteryn_web::render(&page));
        }
        Err(e) => return Err(e),
    };
    page.watchlisted =
        crate::console::integrity::watch_badge(&s.pool, context, &format!("account:{id}"))
            .await
            .label(page.lang);
    page.integrity_flagged =
        crate::console::integrity::flag_badge(&s.pool, context, id, page.lang).await;
    page.sensitive_history = crate::console::integrity::sensitive_visible(&s.pool, context).await;
    page.characters_search = s.flags.characters;
    page.edit_fields = s
        .account_fields(context, id, verification_delivery(onboarding))
        .await?
        .into_iter()
        .map(|(field, value, editable)| EditField {
            editable,
            key: field.key(),
            label: page.t(field.key()),
            value,
        })
        .collect();
    page.comments = s.profile_comments(context, id).await?;
    if query.comment_cleared == Some(true) {
        page.feedback = page.t("comment-cleared");
    }
    if let Some(changed) = query.edited {
        page.feedback = page.t(if changed {
            "edit-saved"
        } else {
            "edit-unchanged"
        });
    }
    if std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() == Ok("true")
        && s.check(context, Permission::ViewAudit).await.is_ok()
    {
        page.audit_label = Some(text(page.lang, "audit"));
    }
    page.account_status = account.status.clone();
    page.flag_edit = can_edit(&s, context, edits::Field::Flag).await?;
    page.status_edit = s.edits.status
        && account.email_verified
        && matches!(account.status.as_str(), "active" | "suspended")
        && can_edit(&s, context, edits::Field::Status).await?;
    page.email_edit = s.edits.email_origin.is_some()
        && account.email_verified
        && account.status == "active"
        && can_edit(&s, context, edits::Field::Email).await?;
    if page.flag_edit || page.status_edit || page.email_edit {
        let protected = edits::target_state(&mut *s.pool.acquire().await?, id)
            .await?
            .is_none_or(|(_, _, protected)| protected);
        page.flag_edit &= !protected;
        page.status_edit &= !protected && id != context.account;
        page.email_edit &= !protected && id != context.account;
    }
    if page.flag_edit {
        page.needs_review = edits::needs_review(&mut *s.pool.acquire().await?, id).await?;
    }
    if page.email_edit
        && let Some(origin) = &s.edits.email_origin
    {
        page.email_edit = readiness::agreed(&s.pool, origin).await.unwrap_or(false);
    }
    if page.email_edit {
        page.pending_email = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM account_email_changes WHERE account_id=$1
             AND initiated_by_staff AND applied_at IS NULL AND cancelled_at IS NULL
             AND reverted_at IS NULL AND expires_at>clock_timestamp())",
        )
        .bind(id)
        .fetch_one(&s.pool)
        .await?;
    }
    account.status = text(page.lang, &format!("status-{}", account.status));
    page.account = Some(account);
    page.can_approve_reset = match s.check(context, Permission::ManageRoles).await {
        Ok(()) => true,
        Err(Error::Authorization(crate::rbac::Error::Denied)) => false,
        Err(error) => return Err(error),
    };
    page.can_kick = s.can_kick(context, id).await?;
    page.game_revocations = match s.game_revocations(context, id).await {
        Ok(records) => Some(records),
        Err(Error::Storage(_)) => None,
        Err(error) => return Err(error),
    };
    page.notes = s.notes(context, id).await?;
    match s.sessions(context, id).await {
        Ok(rows) => page.sessions = rows,
        Err(Error::Unavailable) => page.sessions_unavailable = true,
        Err(e) => return Err(e),
    }
    // The account-to-character projection is an owner-only read.
    if context.account == id {
        match s.characters(context, id).await {
            Ok(rows) => page.characters = rows,
            Err(Error::Unavailable | Error::NotFound | Error::Denied) => {
                page.characters_unavailable = true;
            }
            Err(e) => return Err(e),
        }
    } else {
        page.characters_unavailable = true;
    }
    match s.coin_hold(context, id).await {
        Ok(hold) => {
            let status = match query.coin_hold.as_deref() {
                Some("released") => text(page.lang, "coin-hold-released"),
                Some("absent") => text(page.lang, "coin-hold-absent"),
                _ if hold.is_none() => text(page.lang, "coin-hold-none"),
                _ => String::new(),
            };
            let debt = s.coin_debt(context, id).await?;
            page.coin_hold = Some(CoinHold {
                id: hold
                    .as_ref()
                    .map(|h| h.hold_id.to_string())
                    .unwrap_or_default(),
                order: hold.map(|h| h.order_id.to_string()).unwrap_or_default(),
                status,
                debt,
            });
        }
        Err(Error::NotFound | Error::Authorization(crate::rbac::Error::Denied)) => (),
        Err(e) => return Err(e),
    }
    page.csrf = session.csrf_token().await?;
    page.issued_evidence = query.evidence.map(|v| v.to_string()).unwrap_or_default();
    if let Some(request) = query.request {
        page.result = request.to_string();
    }
    Ok(oteryn_web::render(&page))
}
async fn can_edit<A: AccountStateReader, I: Accounts>(
    players: &Players<A, I>,
    actor: CheckContext,
    field: edits::Field,
) -> Result<bool, Error> {
    match players.check(actor, field.permission()).await {
        Ok(()) => Ok(true),
        Err(Error::Denied | Error::Authorization(crate::rbac::Error::Denied)) => Ok(false),
        Err(error) => Err(error),
    }
}

async fn change<A: AccountStateReader, I: Accounts>(
    State(s): State<Arc<Players<A, I>>>,
    Extension(context): Extension<CheckContext>,
    Extension(authority): Extension<MutationAuthorization>,
    (csrf, chrome): (
        Option<Extension<oteryn_web::csrf::Verified>>,
        Option<Extension<oteryn_ui::Chrome>>,
    ),
    (Path(id), onboarding): (Path<Uuid>, Option<Extension<OnboardingAvailability>>),
    headers: HeaderMap,
    form: Result<Form<Action>, axum::extract::rejection::FormRejection>,
) -> Result<Response, Error> {
    let lang = oteryn_web::negotiate(&headers);
    let form = match form {
        Ok(Form(form)) => form,
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            return Ok((error.status(), lang.text("error-422-description")).into_response());
        }
        Err(error) => return Ok(error.into_response()),
    };
    let mut location = format!("/admin/players/{id}");
    if form.action == "note" && form.submission.is_none() {
        match s.note(context, id, &form.body).await {
            Ok(()) => {}
            Err(Error::BadInput) => {
                return Ok(
                    (StatusCode::BAD_REQUEST, lang.text("error-400-description")).into_response(),
                );
            }
            Err(error) => return Err(error),
        }
        return Ok(Redirect::to(&location).into_response());
    }
    if form.action == "clear-comment" {
        let view_authority = authority.clone();
        let result = staff_actions::run(
            &s.pool,
            staff_actions::Guard {
                actor: context,
                authority: &authority,
                csrf: csrf.map(|Extension(proof)| proof),
            },
            staff_actions::Action {
                permission: Permission::ManageSupportEnforcement,
                reason: &form.reason,
                reason_codes: &[staff_actions::ACCOUNT_REASON],
                step_up: staff_actions::StepUp::SessionMfa,
            },
            || {
                let digest = form.seen.clone().filter(|seen| seen.len() == 64);
                match (form.character, digest) {
                    (Some(character), Some(seen)) if !id.is_nil() => {
                        Ok((vec![id], (character, seen)))
                    }
                    _ => Err(staff_actions::Error::Invalid),
                }
            },
            move |db, (character, seen)| {
                Box::pin(async move {
                    use crate::rbac::MutationCheck;
                    view_authority
                        .check(db, context, Permission::ManageSupportTickets)
                        .await?;
                    comment::clear(db, context.account, id, character, &seen).await
                })
            },
        )
        .await;
        let response = match result {
            Ok(()) => Redirect::to(&format!("{location}?comment_cleared=true")).into_response(),
            Err(staff_actions::Error::Conflict) => {
                let mut page = Page::new(language(&headers));
                page.feedback = page.t("comment-changed");
                page.edit_target = Some(id);
                render_status(&page, StatusCode::CONFLICT)
            }
            Err(error) => {
                let fallback = oteryn_ui::Registry::default().chrome(
                    language(&headers),
                    &location,
                    oteryn_ui::Account::Anonymous,
                );
                error.response(chrome.as_ref().map_or(&fallback, |Extension(value)| value))
            }
        };
        return Ok(response);
    }
    if let Some(field) = edits::Field::parse(&form.action) {
        let view_authority = authority.clone();
        let result = staff_actions::run(
            &s.pool,
            staff_actions::Guard {
                actor: context,
                authority: &authority,
                csrf: csrf.map(|Extension(proof)| proof),
            },
            staff_actions::Action {
                permission: field.permission(),
                reason: &form.reason,
                reason_codes: &[staff_actions::ACCOUNT_REASON],
                step_up: staff_actions::StepUp::SessionMfa,
            },
            || {
                if id.is_nil() {
                    return Err(staff_actions::Error::Invalid);
                }
                Ok((
                    vec![id],
                    field.validate(&form.body, &s.edits, form.submission)?,
                ))
            },
            move |db, edit| {
                Box::pin(async move {
                    use crate::rbac::MutationCheck;
                    view_authority
                        .check(db, context, Permission::ManageSupportTickets)
                        .await?;
                    edit.apply(db, context.account, id).await
                })
            },
        )
        .await;
        let response = match result {
            Ok(()) => Redirect::to(&location).into_response(),
            Err(error) => {
                let fallback = oteryn_ui::Registry::default().chrome(
                    language(&headers),
                    &location,
                    oteryn_ui::Account::Anonymous,
                );
                error.response(chrome.as_ref().map_or(&fallback, |Extension(value)| value))
            }
        };
        return Ok(response);
    }
    if let Some(key) = form.action.strip_prefix("edit-") {
        let field = Field::ALL
            .into_iter()
            .find(|field| field.key() == key)
            .ok_or(Error::BadInput)?;
        let value = form.value.as_deref().ok_or(Error::BadInput)?;
        match s
            .edit(
                context,
                id,
                field,
                value,
                &form.reason,
                verification_delivery(onboarding),
            )
            .await
        {
            Ok(changed) => location.push_str(if changed {
                "?edited=true"
            } else {
                "?edited=false"
            }),
            Err(
                error
                @ (Error::BadInput | Error::Conflict | Error::VerificationDeliveryUnavailable),
            ) => {
                let (status, message) = match error {
                    Error::BadInput => (StatusCode::BAD_REQUEST, "edit-invalid"),
                    Error::Conflict => (StatusCode::CONFLICT, "edit-conflict"),
                    _ => (StatusCode::SERVICE_UNAVAILABLE, "edit-delivery-paused"),
                };
                let mut page = Page::new(language(&headers));
                page.feedback = page.t(message);
                page.edit_target = Some(id);
                return Ok(render_status(&page, status));
            }
            Err(error) => return Err(error),
        }
        return Ok(Redirect::to(&location).into_response());
    }
    match form.action.as_str() {
        "logout" => s.logout_all(context, id, &form.reason).await?,
        "kick" => {
            s.kick(
                context,
                id,
                form.request.ok_or(Error::BadInput)?,
                &form.reason,
            )
            .await?;
            location.push_str("#game-revocations");
        }
        "release-coin-hold" => {
            let released = s
                .release_coin_hold(context, id, form.hold.ok_or(Error::BadInput)?, &form.reason)
                .await?;
            location.push_str(if released.is_some() {
                "?coin_hold=released"
            } else {
                "?coin_hold=absent"
            });
        }
        "verify-identity" => {
            let evidence = s
                .attest_reset_evidence_for(context, form.ticket.ok_or(Error::BadInput)?, id)
                .await?;
            location.push_str(&format!("?evidence={evidence}"));
        }
        "request-reset" => {
            let request = s
                .request_reset(
                    context,
                    id,
                    form.evidence.ok_or(Error::BadInput)?,
                    &form.reason,
                )
                .await?;
            location.push_str(&format!("?request={request}"));
        }
        "approve-reset" => {
            s.approve_reset(context, id, form.request.ok_or(Error::BadInput)?)
                .await?
        }
        _ => return Err(Error::BadInput),
    }
    Ok(Redirect::to(&location).into_response())
}
fn verification_delivery(onboarding: Option<Extension<OnboardingAvailability>>) -> bool {
    OnboardingAvailability::or_available(onboarding).verification_delivery
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn localized_escaped_responsive_page() -> Result<(), Box<dyn std::error::Error>> {
        for lang in ["pl", "en"] {
            let mut page = Page::new(lang);
            page.account = Some(Account {
                id: Uuid::now_v7(),
                status: "active".into(),
                locale: lang.into(),
                email_verified: true,
            });
            page.notes = vec!["<script>alert(1)</script>".into()];
            let html = page.render()?;
            if let Ok(directory) = std::env::var("PORTAL_TEST_RENDER_DIR") {
                std::fs::write(
                    std::path::Path::new(&directory).join(format!("players-{lang}.html")),
                    &html,
                )?;
            }
            assert!(html.contains("width=device-width"));
            assert!(html.contains("&#60;script&#62;") || html.contains("&lt;script&gt;"));
            assert!(!html.contains("<script>"));
            for key in [
                "title",
                "query",
                "sessions",
                "characters",
                "notes",
                "reset",
                "approve",
                "unavailable",
            ] {
                assert!(!text(lang, key).is_empty());
            }
            assert!(html.contains("name=\"_csrf\""));
            assert!(html.contains("for=\"note\""));
            assert!(html.contains("id=\"game-revocations\""));
            assert!(!html.contains("value=\"kick\""));
            assert!(html.contains(&text(lang, "revocation-game-status")));
            assert!(html.contains(&text(lang, "unavailable")));

            page.can_kick = true;
            page.game_revocations = Some(Vec::new());
            let enabled = page.render()?;
            assert!(enabled.contains("value=\"kick\""));
            assert!(enabled.contains("for=\"kick-reason\""));
            assert!(enabled.contains(&text(lang, "revocation-empty")));

            page.account = None;
            page.revocation_export = Some(false);
            let disabled = page.render()?;
            assert!(disabled.contains(&text(lang, "revocation-disabled")));
            assert!(disabled.contains(&text(lang, "revocation-consumer-status")));
        }
        Ok(())
    }
}
