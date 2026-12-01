//! Staff-only presentation and publication controls for immutable world versions.
use std::sync::Arc;

use crate::{
    WorldOptions, WorldStore,
    catalog::{self, CatalogStore, Source, review},
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{AccountStateReader, Authorizer, CheckContext, Permission},
    web::{PanelConfig, PortalIdentity, StaffSession},
};
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

struct Panel<A> {
    pool: PgPool,
    enabled: bool,
    auth: Arc<Authorizer<A>>,
}
struct NativeConfig {
    source: Option<Source>,
    publication: bool,
}
/// Uses the same trusted session adapter and account-state reader as the staff panel.
/// The default adapter intentionally denies until identity integration is installed.
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let enabled = std::env::var("OTERYN_WORLD_ADMIN").is_ok_and(|v| v == "true");
    if !enabled {
        return Ok(Router::new());
    }
    oteryn_admin::web::configured_guard(
        routes(
            pool.clone(),
            enabled,
            PortalIdentity::configured(pool.clone()),
            Source::configured().ok().flatten(),
            crate::catalog::publication_enabled(),
        ),
        pool,
        Permission::GameCatalogAccess,
    )
}
/// Wrap routes in the shared staff host, session, CSRF, MFA and permission guard.
pub fn router<I: StaffSession, A: AccountStateReader + Clone + 'static>(
    pool: PgPool,
    config: PanelConfig,
    options: WorldOptions,
    identity: I,
    accounts: A,
) -> Router {
    if !options.enabled {
        return Router::new();
    }
    guarded_router(
        pool,
        config,
        identity,
        accounts,
        Source::configured().ok().flatten(),
        crate::catalog::publication_enabled(),
    )
}
fn guarded_router<I: StaffSession, A: AccountStateReader + Clone + 'static>(
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
    native_source: Option<Source>,
    native_publication: bool,
) -> Router {
    oteryn_admin::web::guarded(
        routes(
            pool.clone(),
            true,
            accounts.clone(),
            native_source,
            native_publication,
        ),
        pool,
        config,
        identity,
        accounts,
        Permission::GameCatalogAccess,
    )
}
fn routes<A: AccountStateReader + 'static>(
    pool: PgPool,
    enabled: bool,
    accounts: A,
    native_source: Option<Source>,
    native_publication: bool,
) -> Router {
    // Do not register game routes while their feature is disabled.
    if !enabled {
        return Router::new();
    }
    let state = Arc::new(Panel {
        auth: Arc::new(Authorizer::new(pool.clone(), accounts)),
        pool,
        enabled,
    });
    let native = Arc::new(NativeConfig {
        source: native_source,
        publication: native_publication,
    });
    let router = Router::new().route("/admin/world", get(page::<A>).post(change::<A>));
    let router = if native.publication && native.source.is_some() {
        router.route(
            "/admin/world/catalog/authorize",
            post(authorize_candidate::<A>),
        )
    } else {
        router
    };
    // Rollback targets exist only for the configured, publication-enabled source.
    let router = match native.source.clone() {
        Some(source) if native.publication => router.layer(Extension(source)),
        _ => router,
    };
    router.layer(Extension(native)).with_state(state)
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    version: Option<Uuid>,
    #[serde(default, deserialize_with = "optional_uuid")]
    compare: Option<Uuid>,
    page: Option<u32>,
    candidate: Option<String>,
}
fn optional_uuid<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Uuid>, D::Error> {
    let value = String::deserialize(d)?;
    if value.is_empty() {
        Ok(None)
    } else {
        value.parse().map(Some).map_err(serde::de::Error::custom)
    }
}
#[derive(sqlx::FromRow)]
struct Version {
    id: Uuid,
    source_commit: String,
    status: String,
}
#[derive(sqlx::FromRow)]
struct Candidate {
    snapshot_id: String,
    source_revision: String,
    received: String,
    version_id: Option<Uuid>,
    selected: bool,
}

#[derive(sqlx::FromRow)]
struct Row {
    kind: String,
    key: String,
    allowed: bool,
    publishable: bool,
    pl: String,
    en: String,
}
#[derive(sqlx::FromRow)]
struct Difference {
    kind: String,
    key: String,
    before: String,
    after: String,
}
#[derive(PartialEq, serde::Serialize, sqlx::FromRow)]
struct LegacyHead {
    version: Option<Uuid>,
    revision: i64,
}

async fn legacy_head<'e>(db: impl sqlx::PgExecutor<'e>) -> Result<LegacyHead, StatusCode> {
    sqlx::query_as(
        "SELECT version_id AS version, (extract(epoch FROM updated_at) * 1000000)::bigint AS revision
         FROM world_active_version WHERE singleton",
    )
    .fetch_one(db)
    .await
    .map_err(unavailable)
}

#[derive(Template)]
#[template(path = "admin/world/index.html", config = "src/admin_askama.toml")]
struct Page {
    lang: &'static str,
    labels: Labels,
    csrf: String,
    versions: Vec<Version>,
    candidates: Vec<Candidate>,
    publication_id: Option<Uuid>,
    legacy_active: String,
    legacy_revision: i64,
    rollback_target: Option<String>,
    rollback_paused: bool,
    can_change_visibility: bool,
    can_change_names: bool,
    selected: String,
    comparison: String,
    number: u32,
    active: String,
    rows: Vec<Row>,
    differences: Vec<Difference>,
    report: String,
    native: Option<NativeStatus>,
    native_schema: &'static str,
}
struct Labels {
    title: String,
    version: String,
    compare: String,
    inspect: String,
    active: String,
    legacy_active: String,
    publish: String,
    rollback: String,
    rollback_paused: String,
    entities: String,
    allowed: String,
    names: String,
    save: String,
    validation: String,
    diff: String,
    before: String,
    after: String,
    limit: String,
    yes: String,
    no: String,
    polish: String,
    english: String,
    page: String,
    native_catalog: String,
    native_unavailable: String,
    native_digest: String,
    native_revision: String,
    native_scope: String,
    native_publication: String,
    native_shop_records: String,
    native_quest_records: String,
    native_pending_contract: String,
    imports: String,
    candidates: String,
    review: String,
    snapshot: String,
    source: String,
    received: String,
    verified: String,
    selected_for_publication: String,
    prepared: String,
    inactive: String,
    unavailable: String,
    back: String,
    activation: String,
}

impl Page {
    fn import_status(&self, status: &str) -> String {
        text(self.lang, status)
    }
}
#[derive(sqlx::FromRow)]
struct NativeStatus {
    snapshot_id: String,
    artifact_sha256: String,
    source_revision: String,
    authority_epoch: String,
    ruleset_id: String,
    content_profile_id: String,
    capabilities: Option<Vec<String>>,
    shop_records: i64,
    quest_records: i64,
}

async fn native_status(
    pool: &PgPool,
    source: &crate::catalog::Source,
    publication_enabled: bool,
) -> Result<Option<NativeStatus>, sqlx::Error> {
    let fence = &source.fence;
    let mut status = sqlx::query_as::<_, NativeStatus>(
        "SELECT c.snapshot_id,c.artifact_sha256,c.source_revision,c.authority_epoch,c.ruleset_id,c.content_profile_id,
                v.capabilities,
                (SELECT count(*) FROM world_catalog_records r WHERE r.snapshot_id=c.snapshot_id
                     AND r.capability_id='npc_shop' AND r.record_class='relation') AS shop_records,
                (SELECT count(*) FROM world_catalog_records r WHERE r.snapshot_id=c.snapshot_id
                     AND r.capability_id='quest' AND r.record_class='entity') AS quest_records
         FROM world_catalog_candidates c
         LEFT JOIN world_catalog_publication p ON p.singleton AND p.snapshot_id=c.snapshot_id
             AND COALESCE(p.configured_snapshot_id,p.snapshot_id)=c.snapshot_id
             AND COALESCE(p.authority_epoch,c.authority_epoch)=c.authority_epoch
         LEFT JOIN world_catalog_versions v ON v.snapshot_id=p.snapshot_id
         WHERE c.snapshot_id=$1 AND c.artifact_sha256=$2 AND c.source_revision=$3
             AND c.authority_epoch=$4 AND c.ruleset_id=$5 AND c.content_profile_id=$6",
    )
    .bind(&fence.snapshot_id)
    .bind(&source.expected_sha256)
    .bind(&fence.source_revision)
    .bind(&fence.authority_epoch)
    .bind(&fence.ruleset_id)
    .bind(&fence.content_profile_id)
    .fetch_optional(pool)
    .await?;
    if !publication_enabled && let Some(status) = &mut status {
        status.capabilities = None;
    }
    Ok(status)
}

fn text(lang: &str, key: &str) -> String {
    let Ok(locale) = lang.parse::<unic_langid::LanguageIdentifier>() else {
        return String::new();
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![locale]);
    let source = if lang == "en" {
        include_str!("../../../templates/admin/world/en.ftl")
    } else {
        include_str!("../../../templates/admin/world/pl.ftl")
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
async fn page<A: AccountStateReader + 'static>(
    State(s): State<Arc<Panel<A>>>,
    Extension(native): Extension<Arc<NativeConfig>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    rollback_source: Option<Extension<Source>>,
    headers: HeaderMap,
    Query(q): Query<Selection>,
) -> Response {
    if let Err(status) = authorize(&s, context, Permission::ViewGameCatalogSnapshots).await {
        return status.into_response();
    }
    if let Some(id) = &q.candidate {
        if q.version.is_some()
            || q.compare.is_some()
            || q.page.is_some()
            || !review::valid_snapshot_id(id)
        {
            return StatusCode::UNPROCESSABLE_ENTITY.into_response();
        }
        return match load_review(&s, &native, context, session, locale(&headers), id).await {
            Ok(page) => oteryn_web::render(&page),
            Err(status) => status.into_response(),
        };
    }
    match load_page(&s, &native, context, session, headers, q, rollback_source).await {
        Ok(page) => oteryn_web::render(&page),
        Err(status) => status.into_response(),
    }
}
fn locale(headers: &HeaderMap) -> &'static str {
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

#[derive(Template)]
#[template(path = "admin/world/review.html", config = "src/admin_askama.toml")]
struct ReviewPage {
    lang: &'static str,
    review: review::Review,
    csrf: String,
}
impl ReviewPage {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}
async fn load_review<A: AccountStateReader>(
    s: &Panel<A>,
    native: &NativeConfig,
    context: CheckContext,
    session: BrowserSession,
    lang: &'static str,
    id: &str,
) -> Result<ReviewPage, StatusCode> {
    let review = review::load(&s.pool, id)
        .await
        .map_err(unavailable)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let eligible = native.publication
        && !review.authorized
        && !review.candidate.retired
        && review.cut.active.as_deref() != Some(id)
        && native
            .source
            .as_ref()
            .is_some_and(|source| review::Pin::from(source) == review.candidate.pin);
    let csrf = if eligible {
        match s
            .auth
            .check(context, Permission::ActivateGameCatalogSnapshots)
            .await
        {
            Ok(()) => session.csrf_token().await.map_err(unavailable)?,
            Err(oteryn_admin::rbac::Error::Storage(_)) => {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Err(_) => String::new(),
        }
    } else {
        String::new()
    };
    Ok(ReviewPage { lang, review, csrf })
}
async fn load_page<A: AccountStateReader>(
    s: &Panel<A>,
    native: &NativeConfig,
    context: CheckContext,
    session: BrowserSession,
    headers: HeaderMap,
    q: Selection,
    rollback_source: Option<Extension<Source>>,
) -> Result<Page, StatusCode> {
    if q.compare.is_some() && (q.version.is_none() || q.version == q.compare) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let number = q.page.unwrap_or(1);
    if !(1..=10000).contains(&number) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let offset = i64::from(number - 1) * 200;
    let store = WorldStore::new(s.pool.clone(), WorldOptions { enabled: s.enabled });
    let legacy_head = legacy_head(&s.pool).await?;
    let legacy_active = legacy_head.version;
    let (catalog_active, rollback_paused): (Option<Uuid>, bool) = sqlx::query_as(
        "SELECT v.version_id,p.rollback_selected AND p.snapshot_id IS NOT NULL
         FROM world_catalog_publication p LEFT JOIN world_catalog_versions v USING(snapshot_id)
         WHERE p.singleton",
    )
    .fetch_one(&s.pool)
    .await
    .map_err(unavailable)?;
    let active = catalog_active.or(legacy_active);
    let requested = q.version.or(active);
    let versions: Vec<Version> = sqlx::query_as(
        "SELECT id,source_commit,status FROM world_versions
         ORDER BY COALESCE(id=$1,false) DESC,created_at DESC,id DESC LIMIT 100",
    )
    .bind(requested)
    .fetch_all(&s.pool)
    .await
    .map_err(unavailable)?;
    let candidates = sqlx::query_as(
        "SELECT c.snapshot_id, c.source_revision,
                to_char(c.received_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS received,
                v.version_id, COALESCE(p.snapshot_id = c.snapshot_id, false) AS selected
         FROM world_catalog_candidates c
         LEFT JOIN world_catalog_versions v USING(snapshot_id)
         CROSS JOIN world_catalog_publication p
         ORDER BY (p.snapshot_id = c.snapshot_id) DESC NULLS LAST,
                  COALESCE(c.snapshot_id=$1,false) DESC, c.received_at DESC, c.snapshot_id
         LIMIT 20",
    )
    .bind(
        native
            .source
            .as_ref()
            .map(|source| source.fence.snapshot_id.as_str()),
    )
    .fetch_all(&s.pool)
    .await
    .map_err(unavailable)?;
    let selected = requested.or_else(|| versions.first().map(|v| v.id));
    let catalog: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM world_catalog_versions WHERE version_id=$1)",
    )
    .bind(selected)
    .fetch_one(&s.pool)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut rows = Vec::new();
    let mut report = String::new();
    let mut import_ready = false;
    let mut differences = Vec::new();
    if let Some(id) = selected {
        let diagnostic = store
            .import_report(id)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .ok_or(StatusCode::NOT_FOUND)?;
        import_ready = diagnostic.status == crate::VersionStatus::Ready;
        report = serde_json::to_string_pretty(&diagnostic)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        rows = sqlx::query_as("SELECT e.kind,e.key,COALESCE(v.allowed,false) AS allowed,e.publishable,COALESCE(n.pl,'') AS pl,COALESCE(n.en,'') AS en FROM world_entities e LEFT JOIN world_visibility v USING(kind,key) LEFT JOIN world_admin_names n USING(kind,key) WHERE e.version_id=$1 AND e.kind=world_canonical_kind(e.kind) ORDER BY e.kind,e.key LIMIT 200 OFFSET $2").bind(id).bind(offset).fetch_all(&s.pool).await.map_err(|_|StatusCode::SERVICE_UNAVAILABLE)?;
        if let Some(other) = q.compare {
            let comparison = store
                .import_report(other)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
                .ok_or(StatusCode::NOT_FOUND)?;
            if comparison.status != crate::VersionStatus::Ready
                || diagnostic.status != crate::VersionStatus::Ready
            {
                return Err(StatusCode::CONFLICT);
            }
            differences = sqlx::query_as("SELECT COALESCE(a.kind,b.kind) AS kind,COALESCE(a.key,b.key) AS key,jsonb_build_object('data',a.data,'publishable',a.publishable)::text AS before,jsonb_build_object('data',b.data,'publishable',b.publishable)::text AS after FROM (SELECT * FROM world_entities WHERE version_id=$1 AND kind=world_canonical_kind(kind)) a FULL JOIN (SELECT * FROM world_entities WHERE version_id=$2 AND kind=world_canonical_kind(kind)) b USING(kind,key) WHERE a.data IS DISTINCT FROM b.data OR a.publishable IS DISTINCT FROM b.publishable ORDER BY kind,key LIMIT 200 OFFSET $3").bind(other).bind(id).bind(offset).fetch_all(&s.pool).await.map_err(|_|StatusCode::SERVICE_UNAVAILABLE)?;
        }
    }
    let lang = locale(&headers);
    let has_permission = |permission| async move {
        match s.auth.check(context, permission).await {
            Ok(()) => Ok(true),
            Err(oteryn_admin::rbac::Error::Storage(_)) => Err(StatusCode::SERVICE_UNAVAILABLE),
            Err(_) => Ok(false),
        }
    };
    let current_legacy = !catalog && selected.is_some() && selected == legacy_active;
    let current_catalog = catalog && selected.is_some() && selected == catalog_active;
    let can_publish = import_ready
        && !catalog
        && !current_legacy
        && has_permission(Permission::ActivateGameCatalogSnapshots).await?;
    let rollback_target = match (&rollback_source, selected) {
        (Some(Extension(source)), Some(version))
            if import_ready
                && catalog
                && !current_catalog
                && has_permission(Permission::ActivateGameCatalogSnapshots).await? =>
        {
            CatalogStore::rollback_target(&s.pool, source, version)
                .await
                .map_err(catalog_error)?
        }
        _ => None,
    };
    let can_change_visibility = import_ready
        && (current_legacy || current_catalog)
        && has_permission(Permission::ManageGameCatalogProfiles).await?;
    let can_change_names = import_ready
        && current_legacy
        && has_permission(Permission::ManageGameCatalogTranslations).await?;
    macro_rules! labels { ($($key:ident),*) => { Labels { $($key: text(lang,stringify!($key))),* } }; }
    Ok(Page {
        native: match &native.source {
            Some(source) => native_status(&s.pool, source, native.publication)
                .await
                .map_err(unavailable)?,
            None => None,
        },
        native_schema: crate::catalog::SCHEMA_VERSION,
        lang,
        labels: labels!(
            title,
            version,
            compare,
            inspect,
            active,
            legacy_active,
            publish,
            rollback,
            rollback_paused,
            entities,
            allowed,
            names,
            save,
            validation,
            diff,
            before,
            after,
            limit,
            yes,
            no,
            polish,
            english,
            page,
            imports,
            candidates,
            review,
            snapshot,
            source,
            received,
            verified,
            selected_for_publication,
            prepared,
            inactive,
            unavailable,
            back,
            activation,
            native_catalog,
            native_unavailable,
            native_digest,
            native_revision,
            native_scope,
            native_publication,
            native_shop_records,
            native_quest_records,
            native_pending_contract
        ),
        csrf: if can_publish
            || rollback_target.is_some()
            || can_change_visibility
            || can_change_names
        {
            session
                .csrf_token()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        } else {
            String::new()
        },
        versions,
        candidates,
        publication_id: can_publish.then(Uuid::now_v7),
        legacy_active: legacy_active.map(|v| v.to_string()).unwrap_or_default(),
        legacy_revision: legacy_head.revision,
        rollback_target,
        rollback_paused: rollback_paused && rollback_source.is_some(),
        can_change_visibility,
        can_change_names,
        selected: selected.map(|v| v.to_string()).unwrap_or_default(),
        comparison: q.compare.map(|v| v.to_string()).unwrap_or_default(),
        number,
        active: active.map(|v| v.to_string()).unwrap_or_default(),
        rows,
        differences,
        report,
    })
}
#[derive(Deserialize)]
struct ChangeForm {
    action: String,
    version: Uuid,
    expected_active: Option<String>,
    expected_revision: Option<i64>,
    publication_id: Option<Uuid>,
    kind: Option<String>,
    key: Option<String>,
    allowed: Option<String>,
    pl: Option<String>,
    en: Option<String>,
}
async fn change<A: AccountStateReader + 'static>(
    State(s): State<Arc<Panel<A>>>,
    Extension(context): Extension<CheckContext>,
    rollback_source: Option<Extension<Source>>,
    Form(form): Form<ChangeForm>,
) -> Response {
    let result = if form.action == "rollback" {
        mutate_with_rollback(
            &s,
            context,
            form,
            rollback_source.as_ref().map(|Extension(source)| source),
        )
        .await
    } else {
        mutate(&s, context, form).await
    };
    match result {
        Ok(()) => Redirect::to("/admin/world").into_response(),
        Err(status) => status.into_response(),
    }
}
#[derive(Deserialize)]
struct AuthorizationForm {
    #[serde(flatten)]
    pin: review::Pin,
    active: String,
    configured: String,
}
async fn authorize_candidate<A: AccountStateReader + 'static>(
    State(s): State<Arc<Panel<A>>>,
    Extension(native): Extension<Arc<NativeConfig>>,
    Extension(context): Extension<CheckContext>,
    Form(form): Form<AuthorizationForm>,
) -> Response {
    match record_authorization(&s, &native, context, &form).await {
        Ok(()) => Redirect::to(&format!("/admin/world?candidate={}", form.pin.snapshot_id))
            .into_response(),
        Err(status) => status.into_response(),
    }
}
async fn record_authorization<A: AccountStateReader>(
    s: &Panel<A>,
    native: &NativeConfig,
    context: CheckContext,
    form: &AuthorizationForm,
) -> Result<(), StatusCode> {
    let source = native
        .source
        .as_ref()
        .filter(|_| native.publication)
        .ok_or(StatusCode::NOT_FOUND)?;
    let permission = Permission::ActivateGameCatalogSnapshots;
    let mut tx = begin_mutation(s, context, permission).await?;
    let cut = review::cut(&mut *tx, false).await.map_err(unavailable)?;
    let pin = review::Pin::from(source);
    if form.pin != pin
        || cut.active.as_deref().unwrap_or_default() != form.active
        || cut.configured.as_deref().unwrap_or_default() != form.configured
        || cut.active.as_deref() == Some(pin.snapshot_id.as_str())
    {
        return Err(StatusCode::CONFLICT);
    }
    let candidate = review::candidate(&mut *tx, &pin.snapshot_id)
        .await
        .map_err(unavailable)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if candidate.retired || candidate.pin != pin {
        return Err(StatusCode::CONFLICT);
    }
    if !review::is_authorized(&mut *tx, &pin, &cut)
        .await
        .map_err(unavailable)?
    {
        audit::append(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: Some(context.account),
                    request_id: Uuid::now_v7(),
                },
                action: review::AUTHORIZE,
                target: &pin.snapshot_id,
                before: json!(cut),
                after: json!(pin),
            },
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    recheck_mutation(s, &mut tx, context, permission).await?;
    tx.commit().await.map_err(unavailable)
}

async fn begin_mutation<A: AccountStateReader>(
    s: &Panel<A>,
    context: CheckContext,
    permission: Permission,
) -> Result<Transaction<'static, Postgres>, StatusCode> {
    authorize(s, context, Permission::ViewGameCatalogSnapshots).await?;
    authorize(s, context, permission).await?;
    if !s.enabled {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut tx = s.pool.begin().await.map_err(unavailable)?;
    oteryn_db::mutation_budget(&mut tx)
        .await
        .map_err(unavailable)?;
    oteryn_admin::rbac::authorize_mutation_with_resources(
        &mut tx,
        &[context.account],
        |connection| {
            Box::pin(async move {
                sqlx::query("SET LOCAL lock_timeout = '250ms'")
                    .execute(&mut *connection)
                    .await?;
                sqlx::query(
                    "SELECT version_id FROM world_active_version WHERE singleton FOR UPDATE",
                )
                .execute(&mut *connection)
                .await?;
                sqlx::query(
                    "SELECT snapshot_id FROM world_catalog_publication WHERE singleton FOR UPDATE",
                )
                .execute(connection)
                .await?;
                Ok(())
            })
        },
        s.auth.as_ref(),
        context,
        &[
            Permission::Access,
            Permission::GameCatalogAccess,
            Permission::ViewGameCatalogSnapshots,
            permission,
        ],
    )
    .await
    .map_err(|error| match error {
        oteryn_admin::rbac::Error::Denied => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    })?;
    Ok(tx)
}
async fn mutate<A: AccountStateReader>(
    s: &Panel<A>,
    context: CheckContext,
    form: ChangeForm,
) -> Result<(), StatusCode> {
    mutate_with_rollback(s, context, form, None).await
}

async fn mutate_with_rollback<A: AccountStateReader>(
    s: &Panel<A>,
    context: CheckContext,
    form: ChangeForm,
    rollback_source: Option<&Source>,
) -> Result<(), StatusCode> {
    let permission = match form.action.as_str() {
        "publish" | "rollback" => Permission::ActivateGameCatalogSnapshots,
        "visibility" => Permission::ManageGameCatalogProfiles,
        "names" => Permission::ManageGameCatalogTranslations,
        _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
    };
    let rollback = if form.action == "rollback" {
        // Authorize before the retained-snapshot precheck reads candidates.
        authorize(s, context, Permission::ViewGameCatalogSnapshots).await?;
        authorize(s, context, permission).await?;
        if !s.enabled {
            return Err(StatusCode::NOT_FOUND);
        }
        let source = rollback_source.ok_or(StatusCode::NOT_FOUND)?;
        if !context.mfa_verified {
            return Err(StatusCode::FORBIDDEN);
        }
        let target = CatalogStore::rollback_target(&s.pool, source, form.version)
            .await
            .map_err(catalog_error)?
            .ok_or(StatusCode::CONFLICT)?;
        CatalogStore::validate_retained(&s.pool, &target)
            .await
            .map_err(catalog_error)?;
        Some((source, target))
    } else {
        None
    };
    let mut tx = begin_mutation(s, context, permission).await?;
    // begin_mutation holds the singleton lock through the head check and audit append.
    let head = legacy_head(&mut *tx).await?;
    let active = head.version;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM world_versions WHERE id=$1")
            .bind(form.version)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
    let Some(status) = status else {
        return Err(StatusCode::NOT_FOUND);
    };
    if status != "ready" {
        return Err(StatusCode::CONFLICT);
    }
    let catalog_snapshot: Option<String> =
        sqlx::query_scalar("SELECT snapshot_id FROM world_catalog_versions WHERE version_id=$1")
            .bind(form.version)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
    let (catalog_active,): (Option<String>,) = sqlx::query_as(
        "SELECT snapshot_id FROM world_catalog_publication WHERE singleton FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(unavailable)?;
    // Serialize with role writers, then recheck current grants before any change.
    for required in [
        Permission::Access,
        Permission::GameCatalogAccess,
        Permission::ViewGameCatalogSnapshots,
        permission,
    ] {
        s.auth
            .check_in(&mut tx, context, required)
            .await
            .map_err(|_| StatusCode::FORBIDDEN)?;
    }
    // Native snapshots use their own review and publication path; rollback selects
    // a retained snapshot. Staff may approve their records here once active.
    if catalog_snapshot.is_some() && !matches!(form.action.as_str(), "visibility" | "rollback") {
        return Err(StatusCode::CONFLICT);
    }
    let (target, before, after) = if let Some((source, target)) = rollback {
        // Recheck against the source high-water mark under the publication lock.
        if CatalogStore::rollback_target(&mut *tx, source, form.version)
            .await
            .map_err(catalog_error)?
            .as_deref()
            != Some(target.as_str())
        {
            return Err(StatusCode::CONFLICT);
        }
        sqlx::query(
            "UPDATE world_catalog_publication
             SET configured_snapshot_id=COALESCE(configured_snapshot_id,snapshot_id),
                 snapshot_id=$1,rollback_selected=true WHERE singleton",
        )
        .bind(&target)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        let after = json!({"snapshot_id":target});
        (target, json!({"snapshot_id":catalog_active}), after)
    } else if form.action == "publish" {
        let publication_id = form
            .publication_id
            .filter(|id| !id.is_nil())
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let version = match form.expected_active.as_deref() {
            Some("") => None,
            Some(version) => Some(
                version
                    .parse()
                    .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?,
            ),
            None => return Err(StatusCode::UNPROCESSABLE_ENTITY),
        };
        let expected = LegacyHead {
            version,
            revision: form
                .expected_revision
                .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
        };
        let before = json!(expected);
        let target = form.version.to_string();

        // The audit receipt commits with the switch and survives later switches.
        let receipt: Option<(Option<Uuid>, String, serde_json::Value)> = sqlx::query_as(
            "SELECT actor, target, before FROM audit_log
             WHERE action='world.publish' AND after ? 'publication_id'
               AND after->>'publication_id'=$1",
        )
        .bind(publication_id.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        if let Some(receipt) = receipt {
            if receipt != (Some(context.account), target, before) {
                return Err(StatusCode::CONFLICT);
            }
            recheck_mutation(s, &mut tx, context, permission).await?;
            return tx.commit().await.map_err(unavailable);
        }
        if head != expected || active == Some(form.version) {
            return Err(StatusCode::CONFLICT);
        }
        crate::store::switch_active(&mut tx, form.version, active)
            .await
            .map_err(|error| match error {
                crate::WorldError::ReleasedPuzzles => StatusCode::CONFLICT,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            })?;
        (
            target,
            before,
            json!({"version":form.version,"publication_id":publication_id}),
        )
    } else {
        let current_catalog = catalog_snapshot.is_some() && catalog_snapshot == catalog_active;
        if active != Some(form.version) && !current_catalog {
            return Err(StatusCode::CONFLICT);
        }
        let kind = form
            .kind
            .as_deref()
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let kind = crate::canonical_kind(kind);
        let key = form
            .key
            .as_deref()
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        crate::types::validate_label(kind, "kind").map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        crate::types::validate_label(key, "key").map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        let publishable: Option<bool> = sqlx::query_scalar(
            "SELECT publishable FROM world_entities WHERE version_id=$1 AND kind=$2 AND key=$3",
        )
        .bind(form.version)
        .bind(kind)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        let Some(publishable) = publishable else {
            return Err(StatusCode::NOT_FOUND);
        };
        let (before, after) = if form.action == "visibility" {
            let allowed = match form.allowed.as_deref() {
                Some("true") => true,
                Some("false") => false,
                _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
            };
            if allowed && !publishable {
                return Err(StatusCode::FORBIDDEN);
            }
            let before: Option<bool> =
                sqlx::query_scalar("SELECT allowed FROM world_visibility WHERE kind=$1 AND key=$2")
                    .bind(kind)
                    .bind(key)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(unavailable)?;
            sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES($1,$2,$3) ON CONFLICT(kind,key) DO UPDATE SET allowed=EXCLUDED.allowed,updated_at=now()").bind(kind).bind(key).bind(allowed).execute(&mut *tx).await.map_err(unavailable)?;
            (json!(before), json!(allowed))
        } else {
            let pl = form.pl.as_deref().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
            let en = form.en.as_deref().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
            for name in [pl, en] {
                crate::types::validate_label(name, "name")
                    .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
                if name.trim().is_empty() {
                    return Err(StatusCode::UNPROCESSABLE_ENTITY);
                }
            }
            let before: Option<(String, String)> =
                sqlx::query_as("SELECT pl,en FROM world_admin_names WHERE kind=$1 AND key=$2")
                    .bind(kind)
                    .bind(key)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(unavailable)?;
            sqlx::query("INSERT INTO world_admin_names(kind,key,pl,en) VALUES($1,$2,$3,$4) ON CONFLICT(kind,key) DO UPDATE SET pl=EXCLUDED.pl,en=EXCLUDED.en,updated_at=now()").bind(kind).bind(key).bind(pl).bind(en).execute(&mut *tx).await.map_err(unavailable)?;
            (json!(before), json!({"pl":pl,"en":en}))
        };
        (
            form.version.to_string(),
            json!({"kind":kind,"key":key,"value":before}),
            json!({"kind":kind,"key":key,"value":after}),
        )
    };
    audit::append(
        &mut tx,
        Entry {
            context: AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action: &format!("world.{}", form.action),
            target: &target,
            before,
            after,
        },
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // Recheck live authority after the final awaited write.
    recheck_mutation(s, &mut tx, context, permission).await?;
    tx.commit().await.map_err(unavailable)?;
    Ok(())
}
async fn recheck_mutation<A: AccountStateReader>(
    s: &Panel<A>,
    tx: &mut Transaction<'_, Postgres>,
    context: CheckContext,
    permission: Permission,
) -> Result<(), StatusCode> {
    for required in [
        Permission::Access,
        Permission::GameCatalogAccess,
        Permission::ViewGameCatalogSnapshots,
        permission,
    ] {
        s.auth
            .check_in(tx, context, required)
            .await
            .map_err(|_| StatusCode::FORBIDDEN)?;
    }
    Ok(())
}
async fn authorize<A: AccountStateReader>(
    s: &Panel<A>,
    context: CheckContext,
    permission: Permission,
) -> Result<(), StatusCode> {
    match s.auth.check(context, permission).await {
        Ok(()) => Ok(()),
        Err(oteryn_admin::rbac::Error::Storage(_)) => Err(StatusCode::SERVICE_UNAVAILABLE),
        Err(_) => {
            let mut tx = s.pool.begin().await.map_err(unavailable)?;
            oteryn_db::mutation_budget(&mut tx)
                .await
                .map_err(unavailable)?;
            audit::append(
                &mut tx,
                Entry {
                    context: AuditContext {
                        actor: Some(context.account),
                        request_id: Uuid::now_v7(),
                    },
                    action: "world.access.denied",
                    target: "/admin/world",
                    before: json!(null),
                    after: json!({"allowed":false,"permission":permission.as_str()}),
                },
            )
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            tx.commit().await.map_err(unavailable)?;
            Err(StatusCode::FORBIDDEN)
        }
    }
}
fn catalog_error(error: catalog::Error) -> StatusCode {
    match error {
        catalog::Error::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::CONFLICT,
    }
}
fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

#[cfg(test)]
#[path = "admin_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "admin_pool_tests.rs"]
mod pool_tests;

#[cfg(test)]
#[path = "last_wait_tests.rs"]
mod last_wait_tests;
