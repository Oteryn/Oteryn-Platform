use super::{Error, Filter, Kind, PATH, Service, tr};
use crate::rbac::{self, AccountStateReader, CheckContext, Permission};
use askama::Template;
use axum::{
    Extension, Form,
    extract::{DefaultBodyLimit, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::{MethodRouter, get},
};
use oteryn_identity::credentials;
use oteryn_web::{
    Language,
    ratelimit::{self, ClientSource, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession},
};
use serde::Deserialize;
use sqlx::PgExecutor;
use std::sync::Arc;

pub(super) const ROUTE: &str = "/admin/console/sanctions/confirm";

pub(super) fn route<A: AccountStateReader + 'static>(
    pool: sqlx::PgPool,
) -> MethodRouter<Arc<Service<A>>> {
    get(show::<A>)
        .post(confirm::<A>)
        .route_layer(axum::middleware::from_fn_with_state(
            RateLimiter::new(pool),
            ratelimit::supply,
        ))
        .route_layer(DefaultBodyLimit::max(8192))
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
    failed: bool,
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
    failed: bool,
) -> Result<Response, Error> {
    let mut response = oteryn_web::render(&Page {
        lang,
        csrf: session.csrf_token().await.map_err(|_| Error::Unavailable)?,
        back: filter.url(PATH, lang),
        failed,
    });
    if failed && response.status().is_success() {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}

async fn check_scope<'a>(
    db: impl PgExecutor<'a>,
    actor: CheckContext,
    filter: &Filter,
) -> Result<(), Error> {
    if let Some(id) = filter.id {
        let allowed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM admin_sanction_reviews r
             JOIN admin_sanction_review_grants g ON g.target_id=r.target_id
             JOIN admin_sanction_review_targets t ON t.id=r.target_id
             WHERE r.id=$1 AND g.staff_id=$2 AND t.account_id<>$2)",
        )
        .bind(id)
        .bind(actor.account)
        .fetch_one(db)
        .await?;
        if !allowed {
            return Err(Error::Denied);
        }
    }
    Ok(())
}

async fn show<A: AccountStateReader>(
    State(service): State<Arc<Service<A>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Query(filter): Query<Filter>,
) -> Result<Response, Error> {
    let lang = filter.validated_language()?;
    service
        .auth
        .check(actor, Permission::GameSanctionRead)
        .await?;
    match service
        .auth
        .check(actor, Permission::GameSanctionWrite)
        .await
    {
        Err(rbac::Error::Denied) => service.auth.check(actor, Kind::Ban.permission()).await?,
        result => result?,
    }
    check_scope(&service.pool, actor, &filter).await?;
    render(lang, &session, &filter, false).await
}

#[derive(Deserialize)]
struct PasswordConfirmation {
    current_password: String,
}

async fn confirm<A: AccountStateReader>(
    State(service): State<Arc<Service<A>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    (Extension(limiter), ClientSource(peer)): (Extension<RateLimiter>, ClientSource),
    Query(filter): Query<Filter>,
    Form(form): Form<PasswordConfirmation>,
) -> Result<Response, Error> {
    let lang = filter.validated_language()?;
    let proof = actor.session_proof.ok_or(Error::Denied)?;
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

    let mut tx = service.pool.begin().await?;
    rbac::mutation_budget(&mut tx).await?;
    let Some((account, hash)) = credentials::authenticated(&mut tx, &proof.session_hash).await?
    else {
        return Err(Error::Denied);
    };
    if account != actor.account {
        return Err(Error::Denied);
    }
    let verified = credentials::verify(form.current_password, hash).await?;
    rbac::lock_accounts_and_mutation(&mut tx, &[account]).await?;
    for permission in [Permission::Access, Permission::GameSanctionRead] {
        service.auth.check_in(&mut tx, actor, permission).await?;
    }
    match service
        .auth
        .check_in(&mut tx, actor, Permission::GameSanctionWrite)
        .await
    {
        Err(rbac::Error::Denied) => {
            service
                .auth
                .check_in(&mut tx, actor, Kind::Ban.permission())
                .await?
        }
        result => result?,
    }
    check_scope(&mut *tx, actor, &filter).await?;
    if !verified {
        tx.rollback().await?;
        return render(lang, &session, &filter, true).await;
    }

    let until = credentials::record_sudo_confirmation(&mut tx, account).await?;
    let rotation = session::rotate_in_transaction(&session, &mut tx, until).await?;
    tx.commit().await?;
    session::apply_rotation(&session, rotation).await;
    Ok(Redirect::to(&filter.url(PATH, lang)).into_response())
}
