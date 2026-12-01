use super::{Error, Filter, Kind, Service, tr};
use crate::rbac::{self, AccountStateReader, CheckContext, Permission};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{DefaultBodyLimit, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_identity::{credentials, navigation};
use oteryn_web::{
    Language,
    ratelimit::{self, ClientSource, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession},
};
use serde::Deserialize;
use sqlx::{PgConnection, PgPool};
use std::sync::Arc;

pub(super) const PATH: &str = "/admin/console/sanction-confirmation";

pub(super) fn enabled() -> bool {
    navigation::sudo_enabled()
}

const BODY_LIMIT: usize = 8192;

pub(super) fn routes<A: AccountStateReader + 'static>(pool: &PgPool) -> Router<Arc<Service<A>>> {
    Router::new()
        .route(PATH, get(show::<A>).post(confirm::<A>))
        .route_layer(DefaultBodyLimit::max(BODY_LIMIT))
        .route_layer(axum::middleware::from_fn_with_state(
            RateLimiter::new(pool.clone()),
            ratelimit::supply,
        ))
}

#[derive(Template)]
#[template(
    path = "sanction_confirmation.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    csrf: String,
    back: String,
    refused: bool,
}

impl Page {
    fn text(&self, key: &str) -> String {
        tr(self.lang, key)
    }
}

async fn render(
    lang: &'static str,
    session: &BrowserSession,
    filter: &Filter,
    refused: bool,
) -> Result<Response, Error> {
    let mut response = oteryn_web::render(&Page {
        lang,
        csrf: session.csrf_token().await?,
        back: filter.url(super::PATH, lang),
        refused,
    });
    if refused && response.status().is_success() {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}

// Keep the grant stable through confirmation. The detail carries the review's
// kind so a mute reviewer cannot use a ban review as a confirmation entry point.
async fn scope(
    conn: &mut PgConnection,
    actor: CheckContext,
    filter: &Filter,
) -> Result<Option<Kind>, Error> {
    sqlx::query_scalar(
        "SELECT r.kind FROM admin_sanction_review_grants g
         JOIN admin_sanction_review_targets t ON t.id=g.target_id
         LEFT JOIN admin_sanction_reviews r ON r.target_id=t.id AND r.id=$2
         WHERE g.staff_id=$1 AND t.account_id<>$1 AND ($2::uuid IS NULL OR r.id IS NOT NULL)
         ORDER BY t.id LIMIT 1 FOR SHARE OF t,g",
    )
    .bind(actor.account)
    .bind(filter.id)
    .fetch_optional(conn)
    .await?
    .ok_or(Error::Denied)
}

async fn authorize<A: AccountStateReader>(
    service: &Service<A>,
    conn: &mut PgConnection,
    actor: CheckContext,
    kind: Option<Kind>,
) -> Result<(), Error> {
    for permission in [Permission::Access, Permission::GameSanctionRead] {
        service.auth.check_in(conn, actor, permission).await?;
    }
    if let Some(kind) = kind {
        service
            .auth
            .check_in(conn, actor, kind.permission())
            .await?;
    } else if let Err(error) = service
        .auth
        .check_in(conn, actor, Permission::GameSanctionWrite)
        .await
    {
        if !matches!(error, rbac::Error::Denied) {
            return Err(error.into());
        }
        service
            .auth
            .check_in(conn, actor, Kind::Ban.permission())
            .await?;
    }
    Ok(())
}

async fn show<A: AccountStateReader>(
    State(service): State<Arc<Service<A>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Query(filter): Query<Filter>,
) -> Result<Response, Error> {
    let lang = filter.language()?;
    let mut conn = service.pool.acquire().await?;
    let kind = scope(&mut conn, actor, &filter).await?;
    authorize(&service, &mut conn, actor, kind).await?;
    render(lang, &session, &filter, false).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordConfirmation {
    _csrf: String,
    current_password: String,
}

async fn confirm<A: AccountStateReader>(
    State(service): State<Arc<Service<A>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    ClientSource(peer): ClientSource,
    Query(filter): Query<Filter>,
    Form(form): Form<PasswordConfirmation>,
) -> Result<Response, Error> {
    let lang = filter.language()?;
    let mut keys = Keys::source(peer);
    keys.account = Some(actor.account.to_string());
    if let Err(denial) = limiter
        .check(NamedPolicy::IdentitySecurityMutation, &[keys])
        .await
    {
        let language = if lang == "en" {
            Language::En
        } else {
            Language::Pl
        };
        return Ok(denial.response(language, false));
    }
    let proof = actor.session_proof.ok_or(Error::Denied)?;
    let mut tx = service.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let Some((account, hash)) = credentials::authenticated(&mut tx, &proof.session_hash).await?
    else {
        return Err(Error::Denied);
    };
    if account != actor.account {
        return Err(Error::Denied);
    }
    let confirmed = credentials::verify(form.current_password, hash).await?;
    // Credential authentication already holds the account lock. Lock the scoped
    // grant before the role-writer fence, then recheck the live MFA and RBAC proof.
    let kind = scope(&mut tx, actor, &filter).await?;
    rbac::lock_accounts_and_mutation(&mut tx, &[account]).await?;
    authorize(&service, &mut tx, actor, kind).await?;
    if !confirmed {
        tx.rollback().await?;
        return render(lang, &session, &filter, true).await;
    }
    let until = credentials::record_sudo_confirmation(&mut tx, account).await?;
    let rotation = session::rotate_in_transaction(&session, &mut tx, until).await?;
    tx.commit().await?;
    session::apply_rotation(&session, rotation).await;
    Ok(Redirect::to(&filter.url(super::PATH, lang)).into_response())
}
