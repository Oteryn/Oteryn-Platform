//! Staff Bazaar surface, guarded by the panel's host, session, CSRF and MFA policy.
use crate::{
    audit::{self, AuditContext, Entry},
    rbac::{AccountStateReader, Authorizer, CheckContext, Permission},
    web::{self, PanelConfig, StaffSession},
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_bazaar::game::runtime::Runtime;
use oteryn_bazaar::moderation::{self, StaffCommand, web::Locale};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;
use uuid::Uuid;
#[cfg(test)]
#[path = "bazaar_tests.rs"]
mod tests;
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("bazaar moderation is disabled")]
    Disabled,
    #[error(transparent)]
    Authorization(#[from] crate::rbac::Error),
    #[error(transparent)]
    Domain(#[from] oteryn_bazaar::Error),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}
#[derive(Debug)]
pub struct StaffBazaar<A> {
    pool: PgPool,
    auth: Authorizer<A>,
    enabled: bool,
    runtime: Option<Runtime>,
}
impl<A: AccountStateReader> StaffBazaar<A> {
    pub fn new(pool: PgPool, accounts: A, enabled: bool) -> Self {
        Self {
            auth: Authorizer::new(pool.clone(), accounts),
            pool,
            enabled,
            runtime: None,
        }
    }
    async fn check(&self, context: CheckContext) -> Result<(), Error> {
        if !context.mfa_verified || !context.require_staff_mfa {
            return Err(crate::rbac::Error::Denied.into());
        }
        if !self.enabled {
            return Err(Error::Disabled);
        }
        self.auth.check(context, Permission::Access).await?;
        self.auth
            .check(context, Permission::ManageMarketplace)
            .await?;
        Ok(())
    }
    async fn check_in(
        &self,
        db: &mut sqlx::PgConnection,
        context: CheckContext,
    ) -> Result<(), Error> {
        if !context.mfa_verified || !context.require_staff_mfa {
            return Err(crate::rbac::Error::Denied.into());
        }
        if !self.enabled {
            return Err(Error::Disabled);
        }
        self.auth.check_in(db, context, Permission::Access).await?;
        self.auth
            .check_in(db, context, Permission::ManageMarketplace)
            .await?;
        Ok(())
    }
    pub async fn execute(&self, context: CheckContext, command: StaffCommand) -> Result<(), Error> {
        self.execute_selected(context, command, None).await
    }
    async fn execute_selected(
        &self,
        context: CheckContext,
        command: StaffCommand,
        selection: Option<policy::Selection>,
    ) -> Result<(), Error> {
        self.check(context).await?;
        let budget = Duration::from_secs(3);
        oteryn_db::with_transaction_deadline(
            &self.pool,
            Instant::now() + budget,
            budget,
            budget,
            async |tx| self.execute_in(tx, context, command, selection).await,
        )
        .await
    }

    async fn execute_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        context: CheckContext,
        command: StaffCommand,
        selection: Option<policy::Selection>,
    ) -> Result<(), Error> {
        crate::rbac::mutation_budget(tx).await?;
        // Bazaar globally locks its exclusive staff moderation gate/target before accounts.
        // Start the shared budget before that first domain lock; the canonical
        // helper retains it while locking ordered accounts and then RBAC.
        let resource_command = command.clone();
        crate::rbac::lock_mutation_resources_with::<Error, _>(tx, move |connection| {
            Box::pin(async move {
                moderation::lock_staff_target(connection, &resource_command).await?;
                Ok(())
            })
        })
        .await?;
        crate::rbac::authorize_mutation(
            tx,
            &[context.account],
            &self.auth,
            context,
            &[Permission::Access, Permission::ManageMarketplace],
        )
        .await?;
        self.check_in(tx, context).await?;
        let mut before = snapshot(tx, command.target()).await?;
        if let Some(selected) = &selection {
            selected.check(tx, self.runtime.as_ref(), &command).await?;
            if !selected.previous.is_nil() {
                before["restriction"] =
                    snapshot(tx, selected.previous).await?["restriction"].take();
            }
        }
        let outcome = moderation::execute_staff(tx, context.account, &command)
            .await
            .map_err(command_error)?;
        self.check_in(tx, context).await?;
        if outcome == moderation::StaffOutcome::Replay {
            return Ok(());
        }
        let mut after = snapshot(tx, command.target()).await?;
        if let Some(selected) = selection {
            after["eligibility_revision"] = Value::from(selected.revision);
        }
        // Preserve the existing audit reason key for consumers of older events.
        after["reason"] = Value::String(command.reason().to_owned());
        audit::append_with_reason(
            tx,
            Entry {
                context: AuditContext {
                    actor: Some(context.account),
                    request_id: Uuid::now_v7(),
                },
                action: command.action(),
                target: &command.target().to_string(),
                before,
                after,
            },
            Some(command.reason()),
        )
        .await?;
        self.check_in(tx, context).await?;
        Ok(())
    }
}
async fn snapshot(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> Result<Value, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'hold', (SELECT jsonb_build_object('revision', h.revision, 'actor', h.actor)
                     FROM bazaar_moderation_holds h WHERE h.listing_id=$1),
            'invalidation', (SELECT coalesce(jsonb_agg(jsonb_build_object(
                                'id', r.id, 'listing_id', r.listing_id, 'hold_revision', r.hold_revision,
                                'requested_by', r.requested_by, 'approved_by', r.approved_by, 'state', r.state
                            ) ORDER BY r.hold_revision,r.id), '[]'::jsonb)
                            FROM bazaar_invalidation_requests r
                            WHERE r.id=$1 OR (r.listing_id=$1 AND r.hold_revision=(
                                SELECT revision FROM bazaar_moderation_holds WHERE listing_id=$1))),
            'report', (SELECT jsonb_build_object('state', state, 'reviewed_by', reviewed_by)
                       FROM bazaar_reports WHERE id=$1),
            'fees', (SELECT jsonb_build_object('coin_bps', coin_bps, 'gold_bps', gold_bps,
                         'listing_fee', listing_fee, 'promotion_price', promotion_price)
                     FROM bazaar_fee_revisions WHERE id=$1),
            'restriction', (SELECT jsonb_build_object('world_id', world_id, 'family', family,
                                'production_key', production_key, 'revision_ref', revision_ref,
                                'minimum_value', minimum_value, 'denied', denied)
                            FROM bazaar_item_restrictions WHERE id=$1)
        )",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
}

fn command_error(error: oteryn_bazaar::Error) -> oteryn_bazaar::Error {
    use oteryn_bazaar::Error::{Database, IdempotencyConflict};
    if let Database(sqlx::Error::Database(source)) = &error
        && source.is_unique_violation()
        && matches!(
            source.constraint(),
            Some(
                "bazaar_one_invalidation_revision"
                    | "bazaar_invalidation_requests_pkey"
                    | "bazaar_fee_revisions_pkey"
                    | "bazaar_item_restrictions_pkey"
            )
        )
    {
        return IdempotencyConflict;
    }
    error
}

mod policy;
mod readiness;

pub fn configured_router(
    pool: PgPool,
    runtime: Option<&oteryn_bazaar::game::runtime::Runtime>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let enabled = std::env::var("OTERYN_BAZAAR_MODERATION").as_deref() == Ok("true");
    let mut app = readiness::routes(pool.clone(), runtime.map(|runtime| runtime.config.clone()));
    if enabled {
        app = app.merge(routes(
            pool.clone(),
            web::PortalIdentity::configured(pool.clone()),
            enabled,
            runtime.cloned(),
        ));
    }
    web::configured_guard(app, pool, Permission::ManageMarketplace)
}
pub fn router<I: StaffSession, A: AccountStateReader + Clone + 'static>(
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
    enabled: bool,
) -> Router {
    let mut app = readiness::routes(pool.clone(), None);
    if enabled {
        app = app.merge(routes(pool.clone(), accounts.clone(), enabled, None));
    }
    web::guarded(
        app,
        pool,
        config,
        identity,
        accounts,
        Permission::ManageMarketplace,
    )
}
fn routes<A: AccountStateReader + 'static>(
    pool: PgPool,
    accounts: A,
    enabled: bool,
    runtime: Option<Runtime>,
) -> Router {
    let mut api = StaffBazaar::new(pool, accounts, enabled);
    api.runtime = runtime;
    Router::new()
        .route("/admin/{lang}/bazaar", get(index::<A>).post(store::<A>))
        .layer(axum::extract::DefaultBodyLimit::max(8192))
        .layer(axum::middleware::from_fn(no_store))
        .with_state(Arc::new(api))
}
async fn no_store(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut r = next.run(req).await;
    r.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    r
}
fn status(error: Error) -> StatusCode {
    match error {
        Error::Disabled => StatusCode::NOT_FOUND,
        Error::Domain(e) => moderation::web::status(e),
        Error::Authorization(crate::rbac::Error::Storage(_)) | Error::Database(_) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        Error::Authorization(_) => StatusCode::FORBIDDEN,
    }
}
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Input {
    action: String,
    id: String,
    listing: String,
    reason: String,
    coin_bps: String,
    gold_bps: String,
    listing_fee: String,
    promotion_price: String,
    world: String,
    family: String,
    production_key: String,
    revision_ref: String,
    minimum_value: String,
    mode: String,
    revision: String,
    previous: String,
    accepted: String,
    #[serde(rename = "_csrf")]
    _csrf: String,
}
impl Input {
    fn command(self) -> Result<StaffCommand, StatusCode> {
        let uuid = |s: &str| {
            s.parse::<Uuid>()
                .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
        };
        let number = |s: &str| {
            s.parse::<i64>()
                .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
        };
        Ok(match self.action.as_str() {
            "suspend" => StaffCommand::Suspend {
                id: uuid(&self.id)?,
                listing: uuid(&self.listing)?,
                reason: self.reason,
            },
            "request" => StaffCommand::RequestInvalidation {
                id: uuid(&self.id)?,
                listing: uuid(&self.listing)?,
                reason: self.reason,
            },
            "approve" => StaffCommand::ApproveInvalidation {
                id: uuid(&self.id)?,
                reason: self.reason,
            },
            "review" => StaffCommand::ReviewReport {
                id: uuid(&self.id)?,
                reason: self.reason,
                accepted: match self.accepted.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
                },
            },
            "fees" => StaffCommand::Fees {
                id: uuid(&self.id)?,
                coin_bps: self
                    .coin_bps
                    .parse()
                    .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?,
                gold_bps: self
                    .gold_bps
                    .parse()
                    .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?,
                listing_fee: number(&self.listing_fee)?,
                promotion_price: number(&self.promotion_price)?,
                reason: self.reason,
            },
            "policy" => {
                let (denied, minimum_value) = match self.mode.as_str() {
                    "deny" => (true, 1),
                    "restore" => (false, 1),
                    "minimum" => {
                        let minimum = number(&self.minimum_value)?;
                        if minimum < 2 {
                            return Err(StatusCode::UNPROCESSABLE_ENTITY);
                        }
                        (false, minimum)
                    }
                    _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
                };
                StaffCommand::RestrictItem {
                    id: uuid(&self.id)?,
                    world: uuid(&self.world)?,
                    family: "item".into(),
                    production_key: self.production_key,
                    revision_ref: self.revision_ref,
                    minimum_value,
                    denied,
                    reason: self.reason,
                }
            }
            "restrict" => StaffCommand::RestrictItem {
                id: uuid(&self.id)?,
                world: uuid(&self.world)?,
                family: self.family,
                production_key: self.production_key,
                revision_ref: self.revision_ref,
                minimum_value: number(&self.minimum_value)?,
                denied: true,
                reason: self.reason,
            },
            _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
        })
    }
}
#[derive(Template)]
#[template(
    source = r#"<!doctype html><html lang="{{ locale.0 }}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{{ self.text("staff") }} · Oteryn</title><link rel="stylesheet" href="/static/css/tokens.css"><link rel="stylesheet" href="/static/css/components.css"></head><body class="op-theme"><main class="op-stack"><h1>{{ self.text("staff") }}</h1><p>{{ self.text("invalidation-help") }}</p><p>{{ self.text("policy-help") }}</p>
<h2>{{ self.text("pending") }}</h2><ul class="op-stack">{% for r in reports %}<li class="op-panel"><p>{{ r.id }}</p><p>{{ r.listing_id }}</p><p>{{ self.text(&r.category) }}</p><p>{{ r.detail }}</p><form method="post"><input type="hidden" name="_csrf" value="{{ csrf }}"><input type="hidden" name="action" value="review"><input type="hidden" name="id" value="{{ r.id }}"><label for="review-{{ r.id }}">{{ self.text("review") }}</label><select id="review-{{ r.id }}" name="accepted" class="op-input"><option value="true">{{ self.text("accepted") }}</option><option value="false">{{ self.text("dismissed") }}</option></select><label for="reason-{{ r.id }}">{{ self.text("reason") }}</label><input class="op-input" id="reason-{{ r.id }}" name="reason" minlength="10" maxlength="500" required><button class="op-button" type="submit">{{ self.text("submit") }}</button></form></li>{% endfor %}</ul>
<section class="op-stack"><h2>{{ self.text("holds") }}</h2><ul>{% for id in holds %}<li>{{ id }}</li>{% endfor %}</ul></section>
{% for section in invalidations %}<section class="op-stack"><h2>{{ self.text(section.label) }}</h2><ul>
{% for row in section.rows %}<li data-invalidation="{{ row.id }}" data-request-state="{{ row.request_state }}" data-listing-state="{{ row.listing_state }}">{{ row.id }} · {{ self.text("listing") }} {{ row.listing }} · {{ self.text(&row.request_label()) }} · {{ self.text("listing-state") }} · {{ self.text(&row.listing_label()) }}</li>{% endfor %}
</ul>{% if let Some(next) = section.next %}<a href="/admin/{{ locale.0 }}/bazaar?pending_after={{ next }}">{{ self.text("invalidation-next") }}</a>{% endif %}</section>{% endfor %}
<section><h2>{{ self.text("fees") }}</h2><ul class="op-stack">{% for fee in fees %}<li class="op-panel"><p>{{ fee.id }}</p><p>{{ self.text("coin-bps") }}: {{ fee.coin_bps }}</p><p>{{ self.text("gold-bps") }}: {{ fee.gold_bps }}</p><p>{{ self.text("listing-fee") }}: {{ fee.listing_fee }}</p><p>{{ self.text("promotion-price") }}: {{ fee.promotion_price }}</p></li>{% endfor %}</ul></section>
<section><h2>{{ self.text("restrict") }}</h2><nav>{% for world in worlds %}<a href="/admin/{{ locale.0 }}/bazaar?world={{ world }}">{{ self.text("world") }} {{ world }}</a> {% endfor %}</nav>
{% if catalogue.is_empty() %}<p>{{ self.text("catalog-unavailable") }}</p>{% endif %}
{% for row in catalogue %}
<form class="op-panel op-stack" method="post">
<h3>{{ row.item.key }} · {{ row.item.version }}</h3>
<p>{{ self.text("world") }} {{ row.item.world }} · {{ self.text("trade-version") }} {{ row.item.revision }} · {{ self.text("trade-quantity") }} {{ row.item.max_quantity }}</p>
<p>{% if !row.item.tradeable %}{{ self.text("game-block") }}{% else if row.denied %}{{ self.text("staff-block") }}{% else if row.minimum > 1 %}{{ self.text("minimum-value") }} {{ row.minimum }}{% else %}{{ self.text("trade-open") }}{% endif %}</p>
<input type="hidden" name="_csrf" value="{{ csrf }}"><input type="hidden" name="action" value="policy">
<input type="hidden" name="id" value="{{ row.request }}"><input type="hidden" name="previous" value="{{ row.previous }}">
<input type="hidden" name="world" value="{{ row.item.world }}"><input type="hidden" name="revision" value="{{ row.item.revision }}">
<input type="hidden" name="production_key" value="{{ row.item.key }}"><input type="hidden" name="revision_ref" value="{{ row.item.version }}">
<label>{{ self.text("minimum-value") }} <input class="op-input" type="number" min="2" name="minimum_value"></label>
<label>{{ self.text("reason") }} <input class="op-input" name="reason" minlength="10" maxlength="500" required></label>
<button class="op-button" name="mode" value="deny">{{ self.text("trade-deny") }}</button>
<button class="op-button" name="mode" value="minimum">{{ self.text("trade-minimum") }}</button>
<button class="op-button" name="mode" value="restore">{{ self.text("trade-restore") }}</button>
</form>{% endfor %}<h3>{{ self.text("trade-history") }}</h3><ul class="op-stack">{% for item in restrictions %}<li class="op-panel"><p>{{ self.text("world") }}: {{ item.world_id }}</p><p>{{ self.text("family") }}: {{ item.family }}</p><p>{{ self.text("production-key") }}: {{ item.production_key }}</p><p>{{ self.text("revision-ref") }}: {{ item.revision_ref }}</p><p>{{ self.text("minimum-value") }}: {{ item.minimum_value }}</p><p>{{ self.text("denied") }}: {% if item.denied %}{{ self.text("yes") }}{% else %}{{ self.text("no") }}{% endif %}</p></li>{% endfor %}</ul></section>
{% for form in forms %}<section><h2>{{ self.text(form.action) }}</h2><form method="post" class="op-panel op-stack"><input type="hidden" name="_csrf" value="{{ csrf }}"><input type="hidden" name="action" value="{{ form.action }}">{% if form.action != "approve" %}<input type="hidden" name="id" value="{{ form.id }}">{% endif %}{% for field in form.fields %}<label for="{{ form.action }}-{{ field.name }}">{{ self.text(field.label) }}</label><input class="op-input" id="{{ form.action }}-{{ field.name }}" name="{{ field.name }}" type="text" value="{{ field.value }}" maxlength="500" required>{% endfor %}<button type="submit" class="op-button">{{ self.text("submit") }}</button></form></section>{% endfor %}</main></body></html>"#,
    ext = "html"
)]
struct Page {
    locale: Locale,
    csrf: String,
    reports: Vec<moderation::PendingReport>,
    holds: Vec<String>,
    invalidations: [InvalidationSection; 3],
    forms: Vec<PanelForm>,
    fees: Vec<FeeRow>,
    restrictions: Vec<RestrictionRow>,
    worlds: Vec<Uuid>,
    catalogue: Vec<policy::Row>,
}
impl Page {
    fn text(&self, key: &str) -> String {
        self.locale.text(key)
    }
}
#[derive(sqlx::FromRow)]
struct FeeRow {
    id: Uuid,
    coin_bps: i32,
    gold_bps: i32,
    listing_fee: i64,
    promotion_price: i64,
}
#[derive(sqlx::FromRow)]
struct RestrictionRow {
    world_id: Uuid,
    family: String,
    production_key: String,
    revision_ref: String,
    minimum_value: i64,
    denied: bool,
}
const INVALIDATION_PAGE_SIZE: usize = 100;

#[derive(Deserialize)]
struct InvalidationPage {
    pending_after: Option<Uuid>,
    world: Option<Uuid>,
}
struct InvalidationSection {
    label: &'static str,
    rows: Vec<InvalidationRow>,
    next: Option<Uuid>,
}

async fn invalidation_sections(
    db: &mut sqlx::PgConnection,
    pending_after: Option<Uuid>,
) -> Result<[InvalidationSection; 3], sqlx::Error> {
    // Keep the classification in one snapshot. Reconciliation retires the
    // current hold on cancellation, so retain only the final approval then.
    let rows: Vec<InvalidationRow> = sqlx::query_as(
        "WITH classified AS NOT MATERIALIZED (
            SELECT r.id, r.listing_id, r.updated_at, l.state::text AS listing_state,
                CASE
                  WHEN h.revision=r.hold_revision THEN r.state
                  WHEN h.listing_id IS NULL AND l.state='cancelled' AND r.state='approved'
                    AND NOT EXISTS (SELECT 1 FROM bazaar_invalidation_requests newer
                        WHERE newer.listing_id=r.listing_id AND newer.hold_revision>r.hold_revision)
                    THEN r.state
                  ELSE 'superseded'
                END AS request_state
            FROM bazaar_invalidation_requests r
            JOIN bazaar_listings l ON l.id=r.listing_id
            LEFT JOIN bazaar_moderation_holds h ON h.listing_id=r.listing_id
         ), pending AS (
            SELECT * FROM classified
            WHERE request_state='pending' AND ($1::uuid IS NULL OR id > $1)
            ORDER BY id LIMIT ($2 + 1)
         ), approved AS (
            SELECT * FROM classified WHERE request_state='approved'
            ORDER BY updated_at DESC, id DESC LIMIT $2
         ), superseded AS (
            SELECT * FROM classified WHERE request_state='superseded'
            ORDER BY updated_at DESC, id DESC LIMIT $2
         )
         SELECT id, listing_id AS listing, request_state, listing_state
         FROM (SELECT * FROM pending UNION ALL SELECT * FROM approved UNION ALL SELECT * FROM superseded) r
         ORDER BY request_state, CASE WHEN request_state='pending' THEN id END, updated_at DESC, id DESC",
    )
    .bind(pending_after)
    .bind(INVALIDATION_PAGE_SIZE as i64)
    .fetch_all(db)
    .await?;
    let [mut pending, mut approved, mut superseded] = [
        "invalidations",
        "invalidation-history",
        "invalidation-superseded-history",
    ]
    .map(|label| InvalidationSection {
        label,
        rows: Vec::new(),
        next: None,
    });
    for row in rows {
        let section = match row.request_state.as_str() {
            "pending" => &mut pending,
            "approved" => &mut approved,
            _ => &mut superseded,
        };
        section.rows.push(row);
    }
    if pending.rows.len() > INVALIDATION_PAGE_SIZE {
        pending.rows.pop();
        pending.next = pending.rows.last().map(|row| row.id);
    }
    Ok([pending, approved, superseded])
}

#[derive(sqlx::FromRow)]
struct InvalidationRow {
    id: Uuid,
    listing: Uuid,
    request_state: String,
    listing_state: String,
}
impl InvalidationRow {
    fn listing_label(&self) -> String {
        format!("listing-state-{}", self.listing_state.replace('_', "-"))
    }

    fn request_label(&self) -> &str {
        match self.request_state.as_str() {
            "pending" => "invalidation-pending",
            "approved" => "invalidation-approved",
            "superseded" => "invalidation-superseded",
            _ => "invalidation-unknown",
        }
    }
}
struct Field {
    name: &'static str,
    label: &'static str,
    value: &'static str,
}
struct PanelForm {
    action: &'static str,
    id: Uuid,
    fields: Vec<Field>,
}
fn form(action: &'static str, fields: &[(&'static str, &'static str, &'static str)]) -> PanelForm {
    PanelForm {
        action,
        id: Uuid::now_v7(),
        fields: fields
            .iter()
            .map(|(name, label, value)| Field { name, label, value })
            .collect(),
    }
}
async fn index<A: AccountStateReader>(
    State(api): State<Arc<StaffBazaar<A>>>,
    Path(lang): Path<String>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    Query(page): Query<InvalidationPage>,
) -> Result<Response, StatusCode> {
    let locale = Locale::parse(&lang)?;
    api.check(context).await.map_err(status)?;
    let csrf = session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut connection = api
        .pool
        .acquire()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let reports = moderation::pending_reports(&mut connection)
        .await
        .map_err(moderation::web::status)?;
    let holds = sqlx::query_scalar(
        "SELECT listing_id::text FROM bazaar_moderation_holds ORDER BY updated_at DESC LIMIT 100",
    )
    .fetch_all(&mut *connection)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let invalidations = invalidation_sections(&mut connection, page.pending_after)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let fees=sqlx::query_as("SELECT id,coin_bps,gold_bps,listing_fee,promotion_price FROM bazaar_fee_revisions ORDER BY created_at DESC,id DESC LIMIT 100").fetch_all(&mut *connection).await.map_err(|_|StatusCode::SERVICE_UNAVAILABLE)?;
    let restrictions=sqlx::query_as("SELECT world_id,family,production_key,revision_ref,minimum_value,denied FROM bazaar_item_restrictions ORDER BY created_at DESC,id DESC LIMIT 100").fetch_all(&mut *connection).await.map_err(|_|StatusCode::SERVICE_UNAVAILABLE)?;
    let worlds = api
        .runtime
        .as_ref()
        .map(|rt| rt.authority().config.worlds.clone())
        .unwrap_or_default();
    let catalogue = if let (Some(rt), Some(world)) =
        (&api.runtime, page.world.or_else(|| worlds.first().copied()))
    {
        let mut tx = sqlx::Connection::begin(&mut *connection)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let rows = policy::catalogue(&mut tx, rt, world)
            .await
            .map_err(status)?;
        tx.commit()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        rows
    } else {
        Vec::new()
    };
    let forms = vec![
        form(
            "suspend",
            &[("listing", "listing", ""), ("reason", "reason", "")],
        ),
        form(
            "request",
            &[("listing", "listing", ""), ("reason", "reason", "")],
        ),
        form(
            "approve",
            &[("id", "identifier", ""), ("reason", "reason", "")],
        ),
        form(
            "fees",
            &[
                ("coin_bps", "coin-bps", "1000"),
                ("gold_bps", "gold-bps", "250"),
                ("listing_fee", "listing-fee", "0"),
                ("promotion_price", "promotion-price", ""),
                ("reason", "reason", ""),
            ],
        ),
        form(
            "restrict",
            &[
                ("world", "world", ""),
                ("family", "family", ""),
                ("production_key", "production-key", ""),
                ("revision_ref", "revision-ref", ""),
                ("minimum_value", "minimum-value", ""),
                ("reason", "reason", ""),
            ],
        ),
    ];
    let page = Page {
        locale,
        csrf,
        reports,
        forms,
        fees,
        restrictions,
        worlds,
        catalogue,
        holds,
        invalidations,
    };
    page.render()
        .map(|s| Html(s).into_response())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}
async fn store<A: AccountStateReader>(
    State(api): State<Arc<StaffBazaar<A>>>,
    Path(lang): Path<String>,
    Extension(context): Extension<CheckContext>,
    input: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    Locale::parse(&lang)?;
    let Form(input) = match input {
        Ok(form) => form,
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            return Ok(invalid_staff_form(&lang));
        }
        Err(error) => return Ok(error.into_response()),
    };
    if matches!(input.action.as_str(), "policy" | "restrict")
        && let Some(seconds) =
            web::charge_staff_quota(&api.pool, context.account, ("staff-bazaar-policy", 30))
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Ok((
            StatusCode::TOO_MANY_REQUESTS,
            [(axum::http::header::RETRY_AFTER, seconds.to_string())],
        )
            .into_response());
    }
    let result = async {
        let selected = policy::Selection::parse(&input)?;
        let command = input.command()?;
        let destination = match (&selected, &command) {
            (Some(_), StaffCommand::RestrictItem { world, .. }) => {
                format!("/admin/{lang}/bazaar?world={world}")
            }
            _ => format!("/admin/{lang}/bazaar"),
        };
        api.execute_selected(context, command, selected)
            .await
            .map_err(status)?;
        Ok(destination)
    }
    .await;
    match result {
        Ok(destination) => Ok(Redirect::to(&destination).into_response()),
        Err(StatusCode::UNPROCESSABLE_ENTITY) => Ok(invalid_staff_form(&lang)),
        Err(error) => Err(error),
    }
}

fn invalid_staff_form(lang: &str) -> Response {
    let language = if lang == "pl" {
        oteryn_web::Language::Pl
    } else {
        oteryn_web::Language::En
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        language.text("error-422-description"),
    )
        .into_response()
}

#[cfg(test)]
mod command_coverage {
    use super::*;
    use crate::rbac::{AccountState, AccountStateUnavailable};
    use sqlx::postgres::PgPoolOptions;

    struct TestAccounts;

    impl AccountStateReader for TestAccounts {
        async fn state(&self, _: Uuid) -> Result<AccountState, AccountStateUnavailable> {
            Ok(AccountState::Active)
        }

        async fn authenticated_in(
            &self,
            _: &mut sqlx::PgConnection,
            context: CheckContext,
        ) -> Result<bool, AccountStateUnavailable> {
            Ok(context.mfa_verified)
        }
    }

    #[tokio::test]
    async fn postgres_moderation_commands_authorize_validate_and_audit()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("moderation_commands_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .after_connect({
                let schema = schema.clone();
                move |conn, _| {
                    let schema = schema.clone();
                    Box::pin(async move {
                        sqlx::query("SELECT set_config('search_path',$1,false)")
                            .bind(schema)
                            .execute(conn)
                            .await?;
                        Ok(())
                    })
                }
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;

        let mut actors = Vec::new();
        for role in ["moderator", "moderator", "moderator", "support"] {
            let actor: Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
                 VALUES($1,'fixture','active','en',now()) RETURNING id",
            )
            .bind(format!("{}@example.invalid", Uuid::now_v7()))
            .fetch_one(&pool)
            .await?;
            sqlx::query(
                "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
            )
            .bind(actor)
            .bind(role)
            .execute(&pool)
            .await?;
            actors.push(CheckContext {
                account: actor,
                require_staff_mfa: true,
                mfa_verified: true,
                session_proof: None,
            });
        }
        let requester = actors[0];
        let reviewer = actors[1];
        let other_reviewer = actors[2];
        let forbidden = actors[3];

        let mut listings = Vec::new();
        for state in ["active", "cancelled"] {
            let listing: Uuid = sqlx::query_scalar(
                "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
                 VALUES(uuidv7(),$1,'item','auction','coins',100,false,$2::bazaar_state,now()+interval '2 days')
                 RETURNING id",
            )
            .bind(forbidden.account)
            .bind(state)
            .fetch_one(&pool)
            .await?;
            listings.push(listing);
        }
        let listing = listings[0];
        let closed = listings[1];
        let report: Uuid = sqlx::query_scalar(
            "INSERT INTO bazaar_reports(id,listing_id,reporter,category,detail)
             VALUES(uuidv7(),$1,$2,'other','Private reporter narrative') RETURNING id",
        )
        .bind(listing)
        .bind(forbidden.account)
        .fetch_one(&pool)
        .await?;
        let request = Uuid::now_v7();
        let fee = Uuid::now_v7();
        let restriction = Uuid::now_v7();
        let suspension = Uuid::now_v7();
        let reason = "Documented moderation decision";
        let fields = [
            ("suspend", suspension, listing, requester, "hold"),
            ("request", request, listing, requester, "invalidation"),
            ("approve", request, listing, reviewer, "invalidation"),
            ("review", report, listing, reviewer, "report"),
            ("fees", fee, listing, reviewer, "fees"),
            ("restrict", restriction, listing, reviewer, "restriction"),
        ];
        let command = |action: &str, id: Uuid, listing: Uuid, reason: &str| {
            Input {
                action: action.into(),
                id: id.to_string(),
                listing: listing.to_string(),
                reason: reason.into(),
                coin_bps: "1000".into(),
                gold_bps: "250".into(),
                listing_fee: "0".into(),
                promotion_price: "100".into(),
                world: listing.to_string(),
                family: "item".into(),
                production_key: "rare".into(),
                revision_ref: "v1".into(),
                minimum_value: "100".into(),
                accepted: "false".into(),
                ..Input::default()
            }
            .command()
            .map_err(|code| std::io::Error::other(code.to_string()))
        };

        let service = StaffBazaar::new(pool.clone(), TestAccounts, true);
        for (action, id, target, actor, snapshot_field) in fields {
            let good = command(action, id, target, reason)?;
            let result = service.execute(forbidden, good.clone()).await;
            assert_eq!(
                result.map_err(status),
                Err(StatusCode::FORBIDDEN),
                "{action}"
            );
            let result = service
                .execute(actor, command(action, id, target, " ")?)
                .await;
            assert_eq!(
                result.map_err(status),
                Err(StatusCode::UNPROCESSABLE_ENTITY),
                "{action}"
            );

            if action == "approve" {
                let result = service.execute(requester, good.clone()).await;
                assert_eq!(result.map_err(status), Err(StatusCode::FORBIDDEN));
            }
            if matches!(action, "suspend" | "request") {
                let result = service
                    .execute(actor, command(action, id, closed, reason)?)
                    .await;
                assert_eq!(
                    result.map_err(status),
                    Err(StatusCode::CONFLICT),
                    "{action}"
                );
            }

            service.execute(actor, good.clone()).await?;
            let (before, after, recorded_by, recorded_reason): (Value, Value, Uuid, Option<String>) =
                sqlx::query_as(
                    "SELECT before,after,actor,staff_reason FROM audit_log WHERE action=$1 AND target=$2",
                )
                .bind(good.action())
                .bind(good.target().to_string())
                .fetch_one(&pool)
                .await?;
            assert_eq!(recorded_by, actor.account, "{action}");
            assert_eq!(recorded_reason.as_deref(), Some(reason), "{action}");
            assert_ne!(before[snapshot_field], after[snapshot_field], "{action}");
            assert!(!before.to_string().contains(reason), "{action}");
            assert!(
                !after[snapshot_field].to_string().contains(reason),
                "{action}"
            );
            assert!(!after.to_string().contains("Private reporter narrative"));

            if action == "approve" {
                let result = service.execute(other_reviewer, good.clone()).await;
                assert_eq!(result.map_err(status), Err(StatusCode::FORBIDDEN));
            }
            if matches!(action, "request" | "review" | "fees" | "restrict") {
                let repeated = if action == "request" {
                    command(action, Uuid::now_v7(), target, reason)?
                } else {
                    good
                };
                let result = service.execute(actor, repeated).await;
                assert_eq!(
                    result.map_err(status),
                    Err(StatusCode::CONFLICT),
                    "{action}"
                );
            }
        }
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action LIKE 'bazaar.%'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 6);
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
        Ok(())
    }
}
