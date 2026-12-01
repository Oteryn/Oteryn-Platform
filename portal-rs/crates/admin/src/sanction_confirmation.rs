//! Recent password confirmation for staff sanction actions.
use crate::rbac::{self, AccountStateReader, Authorizer, CheckContext, Permission};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use oteryn_identity::credentials;
use oteryn_web::{
    Language,
    ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession},
};
use serde::Deserialize;
use sqlx::{PgConnection, PgPool};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(crate) enum Flow {
    Review,
    Game,
}

const REVIEW_WRITERS: &[Permission] = &[Permission::GameSanctionWrite, Permission::GameSanctionBan];

impl Flow {
    fn path(self) -> &'static str {
        match self {
            Self::Review => "/admin/console/sanction-confirmation",
            Self::Game => "/admin/moderation/game-sanction-confirmation",
        }
    }

    pub(crate) fn link(self, lang: &str, id: Option<Uuid>) -> String {
        localized(self.path(), lang, id)
    }

    fn return_path(self, lang: &str, id: Option<Uuid>) -> String {
        match self {
            Self::Review => localized("/admin/console/sanctions", lang, id),
            Self::Game => "/admin/moderation/enforcement/create".into(),
        }
    }

    fn permissions(self) -> &'static [Permission] {
        match self {
            Self::Review => &[Permission::Access, Permission::GameSanctionRead],
            Self::Game => &[
                Permission::Access,
                Permission::ManageSupportEnforcement,
                Permission::GameSanctionRead,
                Permission::GameSanctionEnforce,
            ],
        }
    }

    pub(crate) async fn check<A: AccountStateReader>(
        self,
        auth: &Authorizer<A>,
        actor: CheckContext,
    ) -> Result<(), rbac::Error> {
        for &permission in self.permissions() {
            auth.check(actor, permission).await?;
        }
        if matches!(self, Self::Review) {
            auth.check_any(actor, REVIEW_WRITERS).await?;
        }
        Ok(())
    }

    async fn check_in<A: AccountStateReader>(
        self,
        auth: &Authorizer<A>,
        conn: &mut PgConnection,
        actor: CheckContext,
    ) -> Result<(), rbac::Error> {
        for &permission in self.permissions() {
            auth.check_in(conn, actor, permission).await?;
        }
        if matches!(self, Self::Review) {
            for &permission in REVIEW_WRITERS {
                match auth.check_in(conn, actor, permission).await {
                    Err(rbac::Error::Denied) => continue,
                    result => return result,
                }
            }
            return Err(rbac::Error::Denied);
        }
        Ok(())
    }
}

fn localized(path: &str, lang: &str, id: Option<Uuid>) -> String {
    let mut path = format!("{path}?lang={lang}");
    if let Some(id) = id {
        path.push_str(&format!("&id={id}"));
    }
    path
}

struct Service<A> {
    pool: PgPool,
    auth: Authorizer<A>,
    flow: Flow,
    limiter: RateLimiter,
}

pub(crate) fn routes<A: AccountStateReader + 'static>(
    pool: PgPool,
    auth: Authorizer<A>,
    flow: Flow,
) -> Router {
    Router::new()
        .route(
            flow.path(),
            oteryn_web::html::get(show::<A>).post(confirm::<A>),
        )
        .layer(DefaultBodyLimit::max(8192))
        .with_state(Arc::new(Service {
            limiter: RateLimiter::new(pool.clone()),
            pool,
            auth,
            flow,
        }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    lang: String,
    id: Option<Uuid>,
}

impl Selection {
    fn language(&self, flow: Flow) -> Result<Language, StatusCode> {
        if self.id.is_some_and(|id| {
            matches!(flow, Flow::Game)
                || id.get_version_num() != 7
                || id.get_variant() != uuid::Variant::RFC4122
        }) {
            return Err(StatusCode::BAD_REQUEST);
        }
        match self.lang.as_str() {
            "en" => Ok(Language::En),
            "pl" => Ok(Language::Pl),
            _ => Err(StatusCode::BAD_REQUEST),
        }
    }
}

#[derive(Deserialize)]
struct Password {
    current_password: String,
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
        crate::console::access::tr(self.lang, key)
    }
}

async fn page(
    session: &BrowserSession,
    lang: Language,
    back: String,
    failed: bool,
) -> Result<Response, StatusCode> {
    let template = Page {
        lang: lang.code(),
        csrf: session.csrf_token().await.map_err(unavailable)?,
        back,
        failed,
    };
    let mut response = if failed {
        oteryn_web::render_form_refusal(StatusCode::UNPROCESSABLE_ENTITY, &template)
    } else {
        oteryn_web::render(&template)
    };
    response.headers_mut().insert(
        header::CONTENT_LANGUAGE,
        HeaderValue::from_static(lang.code()),
    );
    Ok(response)
}

async fn show<A: AccountStateReader>(
    State(service): State<Arc<Service<A>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Query(selection): Query<Selection>,
) -> Result<Response, StatusCode> {
    let lang = selection.language(service.flow)?;
    service
        .flow
        .check(&service.auth, actor)
        .await
        .map_err(authorization)?;
    page(
        &session,
        lang,
        service.flow.return_path(lang.code(), selection.id),
        false,
    )
    .await
}

async fn confirm<A: AccountStateReader>(
    State(service): State<Arc<Service<A>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    ClientSource(peer): ClientSource,
    Query(selection): Query<Selection>,
    Form(form): Form<Password>,
) -> Result<Response, StatusCode> {
    let lang = selection.language(service.flow)?;
    service
        .flow
        .check(&service.auth, actor)
        .await
        .map_err(authorization)?;
    let proof = actor.session_proof.ok_or(StatusCode::FORBIDDEN)?;
    let mut keys = Keys::source(peer);
    keys.account = Some(actor.account.to_string());
    if let Err(denial) = service
        .limiter
        .check(NamedPolicy::IdentitySecurityMutation, &[keys])
        .await
    {
        return Ok(denial.response(lang, false));
    }

    let back = service.flow.return_path(lang.code(), selection.id);
    let mut tx = service.pool.begin().await.map_err(unavailable)?;
    rbac::mutation_budget(&mut tx).await.map_err(unavailable)?;
    let Some((account, hash)) = credentials::authenticated(&mut tx, &proof.session_hash)
        .await
        .map_err(unavailable)?
    else {
        return Err(StatusCode::FORBIDDEN);
    };
    if account != actor.account {
        return Err(StatusCode::FORBIDDEN);
    }
    let verified = credentials::verify(form.current_password, hash)
        .await
        .map_err(unavailable)?;
    // The account is already locked by authenticated. Recheck grants and the
    // durable MFA session under the role-writer fence before rotating it.
    rbac::lock_accounts_and_mutation(&mut tx, &[])
        .await
        .map_err(unavailable)?;
    service
        .flow
        .check_in(&service.auth, &mut tx, actor)
        .await
        .map_err(authorization)?;
    if !verified {
        tx.rollback().await.map_err(unavailable)?;
        return page(&session, lang, back, true).await;
    }

    let until = credentials::record_sudo_confirmation(&mut tx, account)
        .await
        .map_err(unavailable)?;
    let rotation = session::rotate_in_transaction(&session, &mut tx, until)
        .await
        .map_err(unavailable)?;
    tx.commit().await.map_err(unavailable)?;
    session::apply_rotation(&session, rotation).await;
    Ok(Redirect::to(&back).into_response())
}

fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

fn authorization(error: rbac::Error) -> StatusCode {
    match error {
        rbac::Error::Storage(error) => unavailable(error),
        _ => StatusCode::FORBIDDEN,
    }
}
