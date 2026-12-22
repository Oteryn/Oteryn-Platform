use super::*;
use axum::{
    Extension, Form, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use oteryn_identity::{credentials, mfa::Mfa};
use oteryn_web::{
    csrf::Verified,
    ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession},
};
use serde::Deserialize;
use std::sync::Arc;

const ACTION: &str = "/console/commands/{request_id}/authorize-recovery";

pub(crate) fn routes(state: commands::Commands) -> Router {
    let enabled = dispatch::enabled();
    crate::control::retention::start_authorization_retention(state.pool.clone());
    let mfa = enabled
        .then(|| Mfa::configured(state.pool.clone()).ok())
        .flatten();
    action_routes(state, enabled, mfa)
}

fn action_routes(state: commands::Commands, enabled: bool, mfa: Option<Mfa>) -> Router {
    if !enabled {
        return Router::new();
    }
    let keys = std::env::var("PORTAL_ADMIN_CONTROL_KEY_REGISTRY_JSON")
        .ok()
        .and_then(|raw| crate::control::recovery::Keys::parse(&raw).ok())
        .map(Arc::new);
    Router::new()
        .route(ACTION, post(authorize))
        .layer(DefaultBodyLimit::max(4096))
        .with_state((state.clone(), mfa.clone()))
        .merge(replay_routes(state, mfa, keys))
}

#[derive(Clone)]
struct ReplayState {
    commands: commands::Commands,
    mfa: Option<Mfa>,
    keys: Option<Arc<crate::control::recovery::Keys>>,
}

fn replay_routes(
    state: commands::Commands,
    mfa: Option<Mfa>,
    keys: Option<Arc<crate::control::recovery::Keys>>,
) -> Router {
    Router::new()
        .route(
            "/console/commands/{request_id}/authorize-replay",
            post(authorize_replay),
        )
        .layer(DefaultBodyLimit::max(4096))
        .with_state(ReplayState {
            commands: state,
            mfa,
            keys,
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FormFields {
    _csrf: String,
    dispatch_ref: i64,
    password: String,
    totp: Option<String>,
}

impl FormFields {
    fn validate(&self) -> Result<(), StatusCode> {
        if self.dispatch_ref <= 0 || self.password.len() > 1024 {
            return Err(StatusCode::BAD_REQUEST);
        }
        if self.password.is_empty() {
            return Err(StatusCode::FORBIDDEN);
        }
        match &self.totp {
            None => Err(StatusCode::FORBIDDEN),
            Some(code) if code.len() == 6 && code.bytes().all(|value| value.is_ascii_digit()) => {
                Ok(())
            }
            Some(_) => Err(StatusCode::BAD_REQUEST),
        }
    }
}

fn status(refusal: Refusal) -> StatusCode {
    match refusal {
        Refusal::Disabled => StatusCode::NOT_FOUND,
        Refusal::Invalid => StatusCode::BAD_REQUEST,
        Refusal::Forbidden => StatusCode::FORBIDDEN,
        Refusal::Conflict => StatusCode::CONFLICT,
        Refusal::Authority(_) | Refusal::Storage(_) | Refusal::Ownership(_) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

async fn authorize(
    State((state, mfa)): State<(commands::Commands, Option<Mfa>)>,
    Extension(context): Extension<rbac::CheckContext>,
    Extension(browser): Extension<BrowserSession>,
    csrf: Option<Extension<Verified>>,
    ClientSource(peer): ClientSource,
    Path(request_id): Path<Uuid>,
    Form(form): Form<FormFields>,
) -> Result<Response, StatusCode> {
    let proof = context.session_proof.ok_or(StatusCode::FORBIDDEN)?;
    if !csrf.is_some_and(|Extension(csrf)| csrf.matches_session(&proof.session_hash)) {
        return Err(StatusCode::FORBIDDEN);
    }
    form.validate()?;
    let mut keys = Keys::source(peer);
    keys.account = Some(context.account.to_string());
    RateLimiter::new(state.pool.clone())
        .check(NamedPolicy::IdentitySecurityMutation, &[keys])
        .await
        .map_err(|error| error.status())?;
    // Password hashing may queue, so it ends before any lock is taken.
    let password = credentials::prove_password(&state.pool, &proof.session_hash, form.password)
        .await
        .map_err(Refusal::from)
        .map_err(status)?;
    let mut tx = begin_staff(&state.pool).await.map_err(status)?;
    let target = lock_target(&mut tx, request_id).await.map_err(status)?;
    if form.dispatch_ref != target.delivery.dispatch_ref {
        return Err(StatusCode::FORBIDDEN);
    }
    state
        .command(target.operation.name)
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let scopes =
        commands::required_permissions(target.operation).map_err(|_| StatusCode::FORBIDDEN)?;
    rbac::authorize_mutation(&mut tx, &[], &state.authorizer(), context, &scopes)
        .await
        .map_err(Refusal::from)
        .map_err(status)?;
    require_target_access(&mut tx, &target, context.account)
        .await
        .map_err(status)?;
    let rotation = confirm(&mut tx, context, proof, (&password, form.totp), mfa)
        .await
        .map_err(status)?;
    let timestamp = db_now(&mut tx)
        .await
        .map_err(Refusal::from)
        .map_err(status)?;
    if !live_ids(&mut tx, &target, timestamp)
        .await
        .map_err(Refusal::from)
        .map_err(status)?
        .is_empty()
    {
        return Err(StatusCode::CONFLICT);
    }
    let id = insert(
        &mut tx,
        context.account,
        &rotation.identity_hash(),
        &target,
        timestamp,
    )
    .await
    .map_err(status)?;
    audit::append(
        &mut tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: Some(context.account),
                request_id,
            },
            action: "console.command.recovery_authorized",
            target: &request_id.to_string(),
            before: Value::Null,
            after: json!({
                "authorization_id": id,
                "dispatch_ref": target.delivery.dispatch_ref,
                "environment": target.delivery.environment,
            }),
        },
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    tx.commit()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    session::apply_rotation(&browser, rotation).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayForm {
    _csrf: String,
    history_ref: String,
    confirm_actor: Option<bool>,
    password: Option<String>,
    totp: Option<String>,
}

async fn authorize_replay(
    State(ReplayState {
        commands: state,
        mfa,
        keys: registry,
    }): State<ReplayState>,
    Extension(context): Extension<rbac::CheckContext>,
    csrf: Option<Extension<Verified>>,
    ClientSource(peer): ClientSource,
    Path(request_id): Path<Uuid>,
    Form(form): Form<ReplayForm>,
) -> Result<Response, StatusCode> {
    use crate::control::{recovery::Error, replay};

    let proof = context.session_proof.ok_or(StatusCode::FORBIDDEN)?;
    if !csrf.is_some_and(|Extension(csrf)| csrf.matches_session(&proof.session_hash)) {
        return Err(StatusCode::FORBIDDEN);
    }
    if form
        .password
        .as_ref()
        .is_some_and(|password| password.len() > 1024)
        || form
            .totp
            .as_ref()
            .is_some_and(|code| code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut keys = Keys::source(peer);
    keys.account = Some(context.account.to_string());
    RateLimiter::new(state.pool.clone())
        .check(NamedPolicy::IdentitySecurityMutation, &[keys])
        .await
        .map_err(|error| error.status())?;
    let input = replay::Authorization {
        history_ref: &form.history_ref,
        reader: context,
    };
    let staff = replay::StaffReplay {
        request_id,
        password: form.password,
        totp: form.totp,
        mfa: mfa.as_ref(),
    };
    let refusal = |error| match error {
        Error::Missing | Error::Disabled => StatusCode::NOT_FOUND,
        Error::Conflict => StatusCode::CONFLICT,
        Error::Invalid | Error::UnknownOperation | Error::Limit => StatusCode::BAD_REQUEST,
        Error::Forbidden | Error::BadSignature | Error::Untrusted | Error::Superseded => {
            StatusCode::FORBIDDEN
        }
        Error::Storage(_) | Error::Fence(_) => StatusCode::SERVICE_UNAVAILABLE,
    };
    if form.confirm_actor == Some(true) {
        replay::confirm_actor(&state.pool, input, staff)
            .await
            .map_err(refusal)?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let (ring, key) = state
        .signer
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let keys = registry.as_deref().ok_or(StatusCode::FORBIDDEN)?;
    let reference = replay::authorize_staff(
        &state.pool,
        input,
        (ring, key),
        staff,
        keys,
        state.store.phase2(),
    )
    .await
    .map_err(refusal)?;
    Ok(axum::Json(json!({"dispatch_ref": reference.to_string()})).into_response())
}

async fn confirm(
    tx: &mut Transaction<'_, Postgres>,
    context: rbac::CheckContext,
    proof: rbac::SessionProof,
    (password, totp): (&credentials::PasswordProof, Option<String>),
    mfa: Option<Mfa>,
) -> Result<session::CommittedRotation, Refusal> {
    let (account, hash) = credentials::authenticated(tx, &proof.session_hash)
        .await?
        .ok_or(Refusal::Forbidden)?;
    if account != context.account || !password.proves(&hash) {
        return Err(Refusal::Forbidden);
    }
    let code = totp.ok_or(Refusal::Forbidden)?;
    let mfa = mfa.ok_or_else(|| sqlx::Error::Protocol("staff MFA is unavailable".into()))?;
    if !mfa.verify_totp_in_connection(tx, account, &code).await? {
        return Err(Refusal::Forbidden);
    }
    let until = credentials::record_sudo_confirmation(tx, account).await?;
    Ok(session::reissue_in_transaction(tx, account, &proof.session_hash, Some(until)).await?)
}

async fn insert(
    tx: &mut Transaction<'_, Postgres>,
    admin: Uuid,
    session_hash: &[u8],
    target: &Target,
    now: OffsetDateTime,
) -> Result<Uuid, Refusal> {
    sqlx::query_scalar(
        "INSERT INTO admin_control_recovery_authorizations
            (id,admin_id,request_id,dispatch_digest,capability,created_at,expires_at,session_id)
         SELECT $1,$2,$3,$4,$5,$6,least($7,idle_expires_at,absolute_expires_at),session_id
         FROM web_sessions WHERE id_hash=$8 AND account_id=$2
           AND least(idle_expires_at,absolute_expires_at)>$6
         RETURNING id",
    )
    .bind(Uuid::now_v7())
    .bind(admin)
    .bind(target.delivery.delivery_id)
    .bind(&target.digest)
    .bind(target.operation.permission)
    .bind(now)
    .bind(now + Duration::seconds(300))
    .bind(session_hash)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Refusal::Forbidden)
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;

#[cfg(test)]
pub(crate) use tests::{authorize_recovery_for_test, fresh_replay_reader, post_fresh_replay};
