//! Command approval inbox and read-only pending R4 preview review.
use super::access::{Backend, Console, Error, Locale, Page, tr};
use crate::{
    control::{
        commands::{self, Commands},
        signer::RiskClass,
    },
    rbac::{CheckContext, Permission},
};
use axum::{
    Extension, Router,
    extract::{OriginalUri, Query, State},
    response::Response,
    routing::get,
};
use std::sync::Arc;
use uuid::Uuid;
pub(super) const PERMISSION: Permission = Permission::ManageRoles;
const EN_PATH: &str = "/en/admin/console/approvals";
const PL_PATH: &str = "/pl/admin/console/approvals";

#[derive(Debug, Clone)]
pub struct Pending {
    pub request_id: Uuid,
    pub requester: Uuid,
    pub operation: String,
    pub target: String,
    pub expires_at: String,
    pub preview_digest: String,
    pub effects: Option<Vec<String>>,
}
pub(super) struct Inbox {
    pub heading: String,
    pub empty: String,
    pub entries: Vec<(Uuid, String)>,
}

async fn inbox(
    commands: &Commands,
    actor: CheckContext,
    lang: &str,
) -> Result<Option<Inbox>, Error> {
    let auth = commands.authorizer();
    let mut operations = std::collections::HashSet::new();
    for op in commands::definitions() {
        if commands.operation(op.name).is_ok()
            && super::commands::can_access(&auth, actor, op).await
        {
            operations.insert(op.name);
        }
    }
    if operations.is_empty() {
        return Ok(None);
    }
    let mut entries = Vec::new();
    let pending = commands
        .pending(actor.account)
        .await
        .map_err(|_| Error::Unavailable)?;
    for intent in pending {
        if !operations.contains(intent.operation.as_str())
            || !intent.pending_for(
                actor.account,
                RiskClass::R3,
                time::OffsetDateTime::now_utc(),
            )
        {
            continue;
        }
        let op = commands
            .operation(&intent.operation)
            .map_err(|_| Error::Unavailable)?;
        let schedule = commands
            .schedule(intent.id)
            .await
            .map_err(|_| Error::Unavailable)?;
        let preview_id = if let Some(schedule) = &schedule {
            if !schedule.awaiting_approval() {
                continue;
            }
            schedule.preview_id
        } else if op.minimum == RiskClass::R3 {
            commands.immediate_preview_id(intent.id).await?
        } else {
            continue;
        };
        if schedule.is_some() || commands.needs_game_preview(op) {
            let Some(preview_id) = preview_id else {
                continue;
            };
            if commands
                .reviewable_preview(preview_id)
                .await
                .map_err(|_| Error::Unavailable)?
                .is_none()
            {
                continue;
            }
        }
        let mut connection = commands.pool.acquire().await?;
        let mut requester_authorized = true;
        for permission in commands::required_permissions(op).map_err(|_| Error::Unavailable)? {
            match auth
                .check_subject_in(&mut connection, intent.requester, permission)
                .await
            {
                Ok(()) => (),
                Err(crate::rbac::Error::Denied) => {
                    requester_authorized = false;
                    break;
                }
                Err(_) => return Err(Error::Unavailable),
            }
        }
        if requester_authorized {
            let target = super::projection::target(
                &serde_json::to_value(&intent.target.0).map_err(|_| Error::Unavailable)?,
            )?;
            entries.push((
                intent.id,
                format!(
                    "{} · {} · {} · {}",
                    intent.operation, target, intent.requester, intent.id
                ),
            ));
        }
    }
    Ok(Some(Inbox {
        heading: super::text(lang, "commands-inbox-heading"),
        empty: super::text(lang, "commands-inbox-empty"),
        entries,
    }))
}

pub(super) fn localized_routes<B: Backend>(state: Arc<Console<B>>, commands: Commands) -> Router {
    if !state.flags.console || commands.enabled().is_err() {
        return Router::new();
    }
    Router::new()
        .route(EN_PATH, get(page::<B>))
        .route(PL_PATH, get(page::<B>))
        .with_state(state)
        .layer(Extension(commands))
}

pub(crate) async fn page<B: Backend>(
    State(state): State<Arc<Console<B>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    headers: axum::http::HeaderMap,
    OriginalUri(uri): OriginalUri,
    commands: Option<Extension<Commands>>,
    Query(input): Query<Locale>,
) -> Result<Response, Error> {
    let lang = match uri.path() {
        EN_PATH => "en",
        PL_PATH => "pl",
        _ => super::locale::select(input.lang.as_deref(), &headers).ok_or(Error::BadInput)?,
    };
    let mut page = Page::new(lang, "approvals");
    page.show_approvals();
    if matches!(uri.path(), EN_PATH | PL_PATH) {
        page.language_paths = Some((PL_PATH, EN_PATH));
    }
    if let Some(Extension(commands)) = commands {
        state.check(actor, Permission::Access.as_str()).await?;
        page.command_approvals = inbox(&commands, actor, lang).await?;
        if page.command_approvals.is_some() {
            super::commands::view_audit(
                &commands.pool,
                actor,
                "console.command.inbox_viewed",
                "command-approvals",
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        }
    }
    if let Err(error) = state.check(actor, PERMISSION.as_str()).await {
        return if page.command_approvals.is_some() {
            page.response()
        } else {
            Err(error)
        };
    }
    let pending = state.backend.for_session(session).approvals(actor).await?;
    let lines = if let Some(rows) = pending {
        let mut lines = Vec::new();
        for row in rows.into_iter().take(100) {
            // The backend has already qualified this stored evidence for the reviewer and target.
            let effects = row.effects.map_or_else(
                || tr(lang, "effects-unavailable"),
                |effects| effects.join(" · "),
            );
            lines.push(format!(
                "R4 · {} · {} · {} · {} · {} · {} · {}",
                row.request_id,
                row.requester,
                row.operation,
                row.target,
                row.expires_at,
                row.preview_digest,
                effects
            ));
        }
        Some(lines)
    } else {
        None
    };
    page.section("pending", lines);
    page.section("review", Some(vec![tr(lang, "read-only")]));
    page.response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        console::access::{Flags, PendingBackend},
        control,
    };
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn adm2_ops_localized_inbox_requires_both_flags() -> Result<(), Box<dyn std::error::Error>>
    {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@localhost/unused")?;
        for (console, enabled) in [(false, false), (true, false), (false, true)] {
            let state = Arc::new(Console {
                pool: pool.clone(),
                flags: Flags { console },
                backend: PendingBackend,
            });
            let store = control::Store::new(pool.clone(), control::Config { enabled });
            let app = localized_routes(state, Commands::new(pool.clone(), store, None, console));
            for path in ["/en/admin/console/approvals", "/pl/admin/console/approvals"] {
                let response = app
                    .clone()
                    .oneshot(Request::get(path).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
        }
        Ok(())
    }
}
