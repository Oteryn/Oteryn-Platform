use crate::{
    Language, OAuthReturnPolicy,
    ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession},
};
use axum::{
    Extension, Form, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use oteryn_gameauth::oauth::{Browser, step_up_page};
use oteryn_identity::mfa::Mfa;
use serde::Deserialize;

pub(crate) fn routes(mfa: Mfa, policy: OAuthReturnPolicy) -> Router {
    Router::new()
        .route("/oauth/step-up", post(complete))
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024))
        .with_state((mfa, policy))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    target: String,
    code: String,
    #[serde(rename = "_csrf")]
    _csrf: String,
}

async fn complete(
    State((mfa, policy)): State<(Mfa, OAuthReturnPolicy)>,
    Extension(session): Extension<BrowserSession>,
    Extension(browser): Extension<Browser>,
    Extension(limiter): Extension<RateLimiter>,
    ClientSource(source): ClientSource,
    form: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let account = browser.account.ok_or(StatusCode::UNAUTHORIZED)?;
    let language = if browser.language == "en" {
        Language::En
    } else {
        Language::Pl
    };
    let mut keys = Keys::source(source);
    keys.pending_account = Some(account.to_string());
    for policy in [
        NamedPolicy::IdentityMfaChallenge,
        NamedPolicy::IdentityMfaChallengeIdentity,
    ] {
        if let Err(denial) = limiter.check(policy, std::slice::from_ref(&keys)).await {
            return Ok(denial.response(language, false));
        }
    }
    let Form(input) = form.map_err(|_| StatusCode::BAD_REQUEST)?;
    if !input.target.starts_with("/oauth/authorize?") || !policy.allows(&input.target) {
        return Err(StatusCode::BAD_REQUEST);
    }

    let mut tx = mfa.pool().begin().await.map_err(unavailable)?;
    oteryn_db::mutation_budget(&mut tx)
        .await
        .map_err(unavailable)?;
    let grant = mfa
        .oauth_step_up_grant(&mut tx, account, &input.code)
        .await
        .map_err(unavailable)?;
    let Some(grant) = grant else {
        tx.commit().await.map_err(unavailable)?;
        return Ok(step_up_page(&browser, &input.target, true));
    };
    let rotation = session::rotate_for_mfa(&session, &mut tx, &grant)
        .await
        .map_err(|error| {
            if matches!(error, sqlx::Error::RowNotFound) {
                StatusCode::UNAUTHORIZED
            } else {
                unavailable(error)
            }
        })?;
    tx.commit().await.map_err(unavailable)?;
    session::apply_rotation(&session, rotation).await;
    Ok(Redirect::to(&input.target).into_response())
}

fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}
