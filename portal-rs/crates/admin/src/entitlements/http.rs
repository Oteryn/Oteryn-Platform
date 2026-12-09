use crate::{audit, rbac::CheckContext, web};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use oteryn_store::{
    entitlement_config::EntitlementLedgerFlags,
    entitlement_read::{AccountHistoryEntry, CurrentRight, EntitlementRead, MAX_PAGE_SIZE},
};
use oteryn_web::observability::RequestId;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

pub(super) const PATH: &str = "/admin/entitlements";
const PAGE_SIZE: u32 = MAX_PAGE_SIZE / 2;

#[derive(Clone)]
struct Inspector {
    pool: PgPool,
    flags: EntitlementLedgerFlags,
}

pub(super) fn routes(pool: PgPool, flags: EntitlementLedgerFlags) -> Router {
    if !flags.enabled() {
        return Router::new();
    }
    Router::new()
        .route(PATH, get(page))
        .with_state(Inspector { pool, flags })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    account: Option<String>,
    offset: Option<u32>,
    lang: Option<String>,
}

impl Filter {
    fn lookup(&self) -> Result<Option<Lookup>, ()> {
        let Some(raw) = self.account.as_deref() else {
            return if self.offset.is_none() {
                Ok(None)
            } else {
                Err(())
            };
        };
        if raw.len() != 36 {
            return Err(());
        }
        let account = Uuid::parse_str(raw).map_err(|_| ())?;
        if account.is_nil() || account.to_string() != raw {
            return Err(());
        }
        let offset = self.offset.unwrap_or_default();
        if !offset.is_multiple_of(PAGE_SIZE) {
            return Err(());
        }
        Ok(Some(Lookup { account, offset }))
    }
}

struct Lookup {
    account: Uuid,
    offset: u32,
}

struct Results {
    current: Vec<CurrentRight>,
    history: Vec<AccountHistoryEntry>,
    more: bool,
}

impl Inspector {
    async fn inspect(
        &self,
        context: audit::AuditContext,
        lookup: &Lookup,
    ) -> Result<Option<Results>, Box<dyn std::error::Error + Send + Sync>> {
        // Use one MVCC snapshot for the account and both projections, and bound
        // lock waits before the reads and the audit append.
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
            .await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1)")
            .bind(lookup.account)
            .fetch_one(&mut *tx)
            .await?;
        let result = if exists {
            let read = EntitlementRead::new(self.flags);
            let mut current = read
                .current_rights(&mut tx, lookup.account, lookup.offset, PAGE_SIZE + 1)
                .await?;
            let mut history = read
                .account_history(&mut tx, lookup.account, lookup.offset, PAGE_SIZE + 1)
                .await?;
            let more = current.len() > PAGE_SIZE as usize || history.len() > PAGE_SIZE as usize;
            current.truncate(PAGE_SIZE as usize);
            history.truncate(PAGE_SIZE as usize);
            Some(Results {
                current,
                history,
                more,
            })
        } else {
            None
        };
        audit::append(
            &mut tx,
            audit::Entry {
                context,
                action: "entitlements.inspected",
                target: &lookup.account.to_string(),
                before: Value::Null,
                after: json!({"found": exists, "offset": lookup.offset}),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }
}

#[derive(Template)]
#[template(path = "admin/entitlements/page.html", config = "src/web_askama.toml")]
struct Page {
    lang: &'static str,
    lookup: Option<Lookup>,
    results: Option<Results>,
    invalid: bool,
    previous: Option<u32>,
    next: Option<u32>,
}

async fn page(
    State(inspector): State<Inspector>,
    Extension(context): Extension<CheckContext>,
    request_id: Option<Extension<RequestId>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Response {
    let mut page = Page {
        lang: web::selected_language(&headers, None),
        lookup: None,
        results: None,
        invalid: false,
        previous: None,
        next: None,
    };
    let filter = Some(raw.as_deref().unwrap_or_default())
        .filter(|query| query.len() <= 256)
        .and_then(|query| serde_urlencoded::from_str::<Filter>(query).ok());
    let status = if let Some(filter) = filter {
        page.lang = web::selected_language(&headers, filter.lang.as_deref());
        match filter.lookup() {
            Ok(Some(lookup)) => {
                let audit_context = audit::AuditContext {
                    actor: Some(context.account),
                    request_id: request_id.map_or_else(Uuid::now_v7, |Extension(id)| id.0),
                };
                let Ok(results) = inspector.inspect(audit_context, &lookup).await else {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                };
                if let Some(results) = &results {
                    page.previous = lookup.offset.checked_sub(PAGE_SIZE);
                    page.next = results
                        .more
                        .then(|| lookup.offset.checked_add(PAGE_SIZE))
                        .flatten();
                }
                page.lookup = Some(lookup);
                page.results = results;
                if page.results.is_some() {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                }
            }
            Ok(None) => StatusCode::OK,
            Err(()) => StatusCode::BAD_REQUEST,
        }
    } else {
        StatusCode::BAD_REQUEST
    };
    page.invalid = status == StatusCode::BAD_REQUEST;
    let mut response = oteryn_web::render(&page);
    if response.status() == StatusCode::OK {
        *response.status_mut() = status;
    }
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::CONTENT_LANGUAGE,
        header::HeaderValue::from_static(page.lang),
    );
    response
}
