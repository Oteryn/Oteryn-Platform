//! Read-only pending R4 review. No mutation endpoint is mounted until the
//! authoritative approval service supplies step-up, distinct actor and digest checks.
use super::access::{Backend, Console, Error, Locale, Page, tr};
use crate::rbac::{CheckContext, Permission};
use axum::{
    Extension,
    extract::{Query, State},
    response::Response,
};
use std::sync::Arc;
use uuid::Uuid;
pub(super) const PERMISSION: Permission = Permission::ManageRoles;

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
pub(crate) async fn page<B: Backend>(
    State(state): State<Arc<Console<B>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    headers: axum::http::HeaderMap,
    Query(input): Query<Locale>,
) -> Result<Response, Error> {
    state.check(actor, PERMISSION.as_str()).await?;
    let lang = super::locale::select(input.lang.as_deref(), &headers).ok_or(Error::BadInput)?;
    let mut page = Page::new(lang, "approvals");
    page.show_approvals();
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
