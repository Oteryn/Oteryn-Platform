//! Staff-only presentation and publication controls for immutable world versions.
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};

use crate::{
    ImportConfig, ImportIssue, ImportReport, WorldOptions, WorldStore,
    catalog::{self, CatalogStore, Source, push, review},
    import::{self, PINNED_GAME_COMMIT},
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, State},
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
    pinned_directory: Option<PathBuf>,
}
/// Deployment-specific artifacts that a legacy World publish needs to serve.
#[derive(Clone, Copy, Debug)]
pub struct PublicationArtifacts(pub fn(String) -> Pin<Box<dyn Future<Output = bool> + Send>>);

struct NativeConfig {
    source: Option<Source>,
    publication: bool,
    /// Set when the running servers publish the catalogue.
    push: Option<push::Settings>,
}

impl NativeConfig {
    /// The staff rollback fence: the configured source or, when the servers
    /// publish, the snapshot their last publication selected.
    async fn rollback_source(
        &self,
        pool: &PgPool,
        configured: Option<Extension<Source>>,
    ) -> Result<Option<Extension<Source>>, StatusCode> {
        if configured.is_none() && self.push.is_some() && self.publication {
            return Ok(push::pinned_source(pool)
                .await
                .map_err(unavailable)?
                .map(Extension));
        }
        Ok(configured)
    }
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
            configured_pinned_directory(),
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
            configured_pinned_directory(),
        ),
        pool,
        config,
        identity,
        accounts,
        Permission::GameCatalogAccess,
    )
}
fn configured_pinned_directory() -> Option<PathBuf> {
    std::env::var_os("OTERYN_WORLD_PINNED_DIRECTORY")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

fn routes<A: AccountStateReader + 'static>(
    pool: PgPool,
    enabled: bool,
    accounts: A,
    native_source: Option<Source>,
    native_publication: bool,
    pinned_directory: Option<PathBuf>,
) -> Router {
    // Do not register game routes while their feature is disabled.
    if !enabled {
        return Router::new();
    }
    let state = Arc::new(Panel {
        auth: Arc::new(Authorizer::new(pool.clone(), accounts)),
        pool,
        enabled,
        pinned_directory,
    });
    let native = Arc::new(NativeConfig {
        source: native_source,
        publication: native_publication,
        push: push::Settings::configured().ok().flatten(),
    });
    let router = Router::new().route("/admin/world", get(page::<A>).post(change::<A>));
    // The operator provides a read-only, provenance-verified export of PINNED_GAME_COMMIT.
    // Filesystem paths and commit labels never come from the HTTP request.
    let router = if let Some(root) = &state.pinned_directory {
        router.merge(
            Router::new()
                .route(
                    "/admin/world/import",
                    get(import_page::<A>).post(stage_import::<A>),
                )
                .layer(DefaultBodyLimit::max(oteryn_web::MAX_BODY_BYTES))
                .layer(Extension(root.clone())),
        )
    } else {
        router
    };
    let router = if native.publication && native.source.is_some() {
        router.route(
            "/admin/world/catalog/authorize",
            post(authorize_candidate::<A>),
        )
    } else {
        router
    };
    let router = if std::env::var("OTERYN_G4_ACHIEVEMENT_CATALOG_ADMIN").as_deref() == Ok("true") {
        router.route(
            "/admin/world/achievement-catalogue",
            post(achievement_catalogue::<A>),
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
#[derive(Template)]
#[template(path = "world/import.html", config = "src/admin_askama.toml")]
struct ImportPage {
    lang: &'static str,
    csrf: String,
    revision: &'static str,
    title: &'static str,
    back: String,
    source: String,
    submit: &'static str,
    rejected: &'static str,
    issues: Vec<ImportIssue>,
}

fn import_title(lang: &str) -> &'static str {
    if lang == "pl" {
        "Import przypiętej wersji świata"
    } else {
        "Import pinned world directory"
    }
}

impl ImportPage {
    fn new(lang: &'static str, csrf: String) -> Self {
        let (submit, rejected) = if lang == "pl" {
            ("Sprawdź i przygotuj wersję", "Import odrzucony")
        } else {
            ("Validate and stage version", "Import rejected")
        };
        Self {
            lang,
            csrf,
            title: import_title(lang),
            submit,
            rejected,
            revision: PINNED_GAME_COMMIT,
            back: text(lang, "title"),
            source: text(lang, "source"),
            issues: Vec::new(),
        }
    }
}

const IMPORT_PERMISSION: Permission = Permission::ImportGameCatalogSnapshots;

async fn prepare_import_page<A: AccountStateReader>(
    s: &Panel<A>,
    context: CheckContext,
    session: BrowserSession,
    headers: &HeaderMap,
) -> Result<ImportPage, StatusCode> {
    authorize(s, context, Permission::ViewGameCatalogSnapshots).await?;
    authorize(s, context, IMPORT_PERMISSION).await?;
    let csrf = session.csrf_token().await.map_err(unavailable)?;
    Ok(ImportPage::new(locale(headers), csrf))
}

async fn import_page<A: AccountStateReader + 'static>(
    State(s): State<Arc<Panel<A>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let page = prepare_import_page(&s, context, session, &headers).await?;
    Ok(oteryn_web::render(&page))
}

async fn stage_import<A: AccountStateReader + 'static>(
    State(s): State<Arc<Panel<A>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Extension(root): Extension<PathBuf>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Response, StatusCode> {
    let page = prepare_import_page(&s, context, session, &headers).await?;
    let result = validate_and_stage(&s, context, root, import::pinned_game_config()).await;
    Ok(render_import_result(page, result))
}

fn render_import_result(
    mut page: ImportPage,
    result: Result<Result<ImportReport, Vec<ImportIssue>>, StatusCode>,
) -> Response {
    let mut response = match result {
        Ok(Ok(report)) => {
            Redirect::to(&format!("/admin/world?version={}", report.version_id)).into_response()
        }
        Ok(Err(issues)) => {
            page.issues = issues;
            oteryn_web::render_form_refusal(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
        Err(status) => status.into_response(),
    };
    if response.status() == StatusCode::UNPROCESSABLE_ENTITY || response.status().is_server_error()
    {
        response
            .extensions_mut()
            .insert(oteryn_web::observability::OperationFailure::ContentImport);
    }
    response
}

async fn validate_and_stage<A: AccountStateReader>(
    s: &Panel<A>,
    context: CheckContext,
    root: PathBuf,
    config: Result<ImportConfig, serde_json::Error>,
) -> Result<Result<ImportReport, Vec<ImportIssue>>, StatusCode> {
    let attempt = Uuid::now_v7();
    let result = match config {
        Ok(config) => {
            match tokio::task::spawn_blocking(move || import::validate_config(root, config)).await {
                Ok(Ok(documents)) => stage_validated(s, context, attempt, &documents)
                    .await
                    .map(Ok)
                    .map_err(|status| (status, "staging transaction failed")),
                Ok(Err(issues)) => Ok(Err(issues)),
                Err(_) => Err((StatusCode::SERVICE_UNAVAILABLE, "validation task failed")),
            }
        }
        Err(_) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "pinned configuration could not be decoded",
        )),
    };
    // The staging transaction has ended. Use the same ID so an ambiguous
    // commit acknowledgement cannot demote or duplicate a committed version.
    let diagnostic;
    let issues = match &result {
        Ok(Ok(_)) => return result.map_err(|(status, _)| status),
        Ok(Err(issues)) => issues,
        Err((_, message)) => {
            diagnostic = vec![ImportIssue {
                file: String::new(),
                pointer: String::new(),
                message: (*message).into(),
            }];
            &diagnostic
        }
    };
    // Keep the original status and immediate diagnostics if storage is unavailable.
    let _recorded =
        WorldStore::record_staff_import_failure(&s.pool, attempt, PINNED_GAME_COMMIT, issues).await;
    result.map_err(|(status, _)| status)
}

async fn stage_validated<A: AccountStateReader>(
    s: &Panel<A>,
    context: CheckContext,
    attempt: Uuid,
    documents: &[import::Document],
) -> Result<ImportReport, StatusCode> {
    let mut tx = begin_mutation(s, context, IMPORT_PERMISSION).await?;
    // begin_mutation holds the world publication lock. The staged audit event
    // distinguishes a staff import from CLI and native versions of the same pin.
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT v.id FROM world_versions v
         WHERE v.source_commit = $1 AND v.status = 'ready'
           AND EXISTS (SELECT 1 FROM audit_log a
                       WHERE a.action = 'world.import.staged' AND a.target = v.id::text)
         ORDER BY v.id LIMIT 1",
    )
    .bind(PINNED_GAME_COMMIT)
    .fetch_optional(&mut *tx)
    .await
    .map_err(unavailable)?;
    if let Some(id) = existing {
        let report = WorldStore::new(s.pool.clone(), WorldOptions { enabled: s.enabled })
            .import_report_on(&mut *tx, id)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        recheck_mutation(s, &mut tx, context, IMPORT_PERMISSION).await?;
        tx.commit().await.map_err(unavailable)?;
        return Ok(report);
    }
    let report = WorldStore::stage_directory(&mut tx, attempt, PINNED_GAME_COMMIT, documents)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    audit::append(
        &mut tx,
        Entry {
            context: AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action: "world.import.staged",
            target: &report.version_id.to_string(),
            before: json!(null),
            after: json!({"source_commit": report.source_commit, "document_count": report.document_count}),
        },
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    recheck_mutation(s, &mut tx, context, IMPORT_PERMISSION).await?;
    tx.commit().await.map_err(unavailable)?;
    Ok(report)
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
    visibility_revision: String,
    names_revision: String,
}
/// Publishable records of one kind that staff have not decided on yet.
#[derive(sqlx::FromRow)]
struct WaitingKind {
    kind: String,
    waiting: i64,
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
    import_link: Option<&'static str>,
    publication_id: Option<Uuid>,
    legacy_active: String,
    legacy_revision: i64,
    rollback_target: Option<crate::catalog::RollbackTarget>,
    rollback_paused: bool,
    can_change_visibility: bool,
    can_change_names: bool,
    selected: String,
    comparison: String,
    number: u32,
    active: String,
    waiting: Vec<WaitingKind>,
    rows: Vec<Row>,
    differences: Vec<Difference>,
    report: String,
    native: Option<NativeStatus>,
    native_schema: &'static str,
    published_by_push: bool,
    deployments: Vec<Deployment>,
}
struct Deployment {
    status: push::WorldStatus,
    primary: bool,
    wiki_differs: bool,
    build_differs: bool,
}
impl Deployment {
    fn new(status: push::WorldStatus, primary: Uuid) -> Self {
        let differs = |other: &Option<String>| {
            matches!((&status.published, other), (Some(a), Some(b)) if a != b)
                || status.published.is_some() && other.is_none()
        };
        let wiki_differs = differs(&status.wiki);
        let build_differs = status.build.is_some()
            && status.published.is_some()
            && status.build != status.published;
        Self {
            primary: status.world_id == primary,
            wiki_differs,
            build_differs,
            status,
        }
    }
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
    restore_configured: String,
    rollback_paused: String,
    entities: String,
    allowed: String,
    waiting: String,
    waiting_help: String,
    show_all: String,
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
    deployments: String,
    world: String,
    publisher: String,
    published_revision: String,
    wiki_revision: String,
    node_build: String,
    warnings: String,
    warn_no_publication: String,
    warn_wiki_differs: String,
    warn_build_differs: String,
    primary_world: String,
    no_warnings: String,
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
    let rollback_source = match native.rollback_source(&s.pool, rollback_source).await {
        Ok(source) => source,
        Err(status) => return status.into_response(),
    };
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
    restore_version: Option<Uuid>,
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
        && !review.candidate.retired
        && native
            .source
            .as_ref()
            .is_some_and(|source| review::Pin::from(source) == review.candidate.pin);
    let can_authorize = eligible
        && !review.authorized
        && (review.cut.rollback_selected || review.cut.active.as_deref() != Some(id));
    let mut restore_version =
        if eligible && review.cut.rollback_selected && review.cut.configured.as_deref() == Some(id)
        {
            review.candidate.version_id
        } else {
            None
        };
    let csrf = if can_authorize || restore_version.is_some() {
        match s
            .auth
            .check(context, Permission::ActivateGameCatalogSnapshots)
            .await
        {
            Ok(()) if can_authorize => session.csrf_token().await.map_err(unavailable)?,
            Ok(()) => String::new(),
            Err(oteryn_admin::rbac::Error::Storage(_)) => {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Err(_) => {
                restore_version = None;
                String::new()
            }
        }
    } else {
        String::new()
    };
    Ok(ReviewPage {
        lang,
        review,
        csrf,
        restore_version,
    })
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
        rows = sqlx::query_as(
            "SELECT e.kind,e.key,COALESCE(v.allowed,false) AS allowed,e.publishable,
                    COALESCE(n.pl,'') AS pl,COALESCE(n.en,'') AS en,
                    COALESCE(v.revision::text,'absent') AS visibility_revision,
                    COALESCE(n.revision::text,'absent') AS names_revision
             FROM world_entities e
             LEFT JOIN world_visibility v USING(kind,key)
             LEFT JOIN world_admin_names n USING(kind,key)
             WHERE e.version_id=$1 AND e.kind=world_canonical_kind(e.kind)
             ORDER BY e.kind,e.key LIMIT 200 OFFSET $2",
        )
        .bind(id)
        .bind(offset)
        .fetch_all(&s.pool)
        .await
        .map_err(unavailable)?;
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
    let waiting = if can_change_visibility {
        sqlx::query_as(
            "SELECT e.kind,count(*) AS waiting FROM world_entities e
             WHERE e.version_id=$1 AND e.publishable AND e.kind=world_canonical_kind(e.kind)
               AND NOT EXISTS (SELECT FROM world_visibility v WHERE v.kind=e.kind AND v.key=e.key)
             GROUP BY e.kind ORDER BY e.kind",
        )
        .bind(selected)
        .fetch_all(&s.pool)
        .await
        .map_err(unavailable)?
    } else {
        Vec::new()
    };
    let can_change_names = import_ready
        && current_legacy
        && has_permission(Permission::ManageGameCatalogTranslations).await?;
    macro_rules! labels { ($($key:ident),*) => { Labels { $($key: text(lang,stringify!($key))),* } }; }
    let deployments = match &native.push {
        Some(settings) => push::world_statuses(&s.pool, settings)
            .await
            .map_err(unavailable)?
            .into_iter()
            .map(|status| Deployment::new(status, settings.primary))
            .collect(),
        None => Vec::new(),
    };
    let native_source = native
        .source
        .as_ref()
        .or_else(|| rollback_source.as_ref().map(|Extension(source)| source));
    Ok(Page {
        published_by_push: native.push.is_some(),
        deployments,
        native: match native_source {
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
            restore_configured,
            rollback_paused,
            entities,
            allowed,
            waiting,
            waiting_help,
            show_all,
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
            native_pending_contract,
            deployments,
            world,
            publisher,
            published_revision,
            wiki_revision,
            node_build,
            warnings,
            warn_no_publication,
            warn_wiki_differs,
            warn_build_differs,
            primary_world,
            no_warnings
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
        import_link: if s.pinned_directory.is_some() && has_permission(IMPORT_PERMISSION).await? {
            Some(import_title(lang))
        } else {
            None
        },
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
        waiting,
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
    expected_rollback_token: Option<String>,
    expected_revision: Option<i64>,
    publication_id: Option<Uuid>,
    kind: Option<String>,
    key: Option<String>,
    allowed: Option<String>,
    pl: Option<String>,
    en: Option<String>,
    row_revision: Option<String>,
}

fn reviewed_revision(value: Option<&str>) -> Result<Option<Uuid>, StatusCode> {
    match value {
        Some("absent") => Ok(None),
        Some(value) => Uuid::parse_str(value)
            .map(Some)
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY),
        None => Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
}

async fn change<A: AccountStateReader + 'static>(
    State(s): State<Arc<Panel<A>>>,
    Extension(native): Extension<Arc<NativeConfig>>,
    Extension(context): Extension<CheckContext>,
    rollback_source: Option<Extension<Source>>,
    artifacts: Option<Extension<PublicationArtifacts>>,
    Form(form): Form<ChangeForm>,
) -> Response {
    let rollback_source = match native.rollback_source(&s.pool, rollback_source).await {
        Ok(source) => source,
        Err(status) => return status.into_response(),
    };
    let result = mutate_with_rollback(
        &s,
        context,
        form,
        rollback_source.as_ref().map(|Extension(source)| source),
        artifacts.map(|Extension(check)| check),
    )
    .await;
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
    #[serde(default)]
    rollback_token: Option<Uuid>,
    #[serde(default)]
    rollback_selected: bool,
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
    if !catalog::epoch_admitted_here(&source.fence.authority_epoch) {
        return Err(StatusCode::CONFLICT);
    }
    let cut = review::cut(&mut *tx, false).await.map_err(unavailable)?;
    let pin = review::Pin::from(source);
    if form.pin != pin
        || cut.active.as_deref().unwrap_or_default() != form.active
        || cut.configured.as_deref().unwrap_or_default() != form.configured
        || cut.rollback_token != form.rollback_token
        || cut.rollback_selected != form.rollback_selected
        || (!cut.rollback_selected && cut.active.as_deref() == Some(pin.snapshot_id.as_str()))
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AchievementCatalogueForm {
    action: AchievementCatalogueAction,
    catalogue_revision: Option<String>,
    #[serde(rename = "_csrf")]
    _csrf: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AchievementCatalogueAction {
    Import,
    Activate,
}

async fn achievement_catalogue<A: AccountStateReader + 'static>(
    State(s): State<Arc<Panel<A>>>,
    Extension(context): Extension<CheckContext>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    Form(form): Form<AchievementCatalogueForm>,
) -> Result<StatusCode, StatusCode> {
    use crate::catalog::achievements::Source;

    let (permission, audit_action) = match (&form.action, &form.catalogue_revision) {
        (AchievementCatalogueAction::Import, None) => {
            (IMPORT_PERMISSION, "world.achievement_catalogue.import")
        }
        (AchievementCatalogueAction::Activate, Some(revision))
            if catalog::achievements::revision(revision) =>
        {
            (
                Permission::ActivateGameCatalogSnapshots,
                "world.achievement_catalogue.activate",
            )
        }
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    authorize(&s, context, Permission::ViewGameCatalogSnapshots).await?;
    authorize(&s, context, permission).await?;
    let source = Source::configured().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let candidate = source.fetch().await.map_err(achievement_catalogue_error)?;
    let revision = candidate.catalogue_revision();
    let mut tx = begin_mutation(&s, context, permission).await?;
    match form.action {
        AchievementCatalogueAction::Import => candidate.persist_inactive(&mut tx).await,
        AchievementCatalogueAction::Activate => {
            if form.catalogue_revision.as_deref() != Some(revision) {
                return Err(StatusCode::CONFLICT);
            }
            candidate.activate(&mut tx).await
        }
    }
    .map_err(achievement_catalogue_error)?;
    audit::append(
        &mut tx,
        Entry {
            context: AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action: audit_action,
            target: revision,
            before: json!(null),
            after: json!({"catalogue_revision": revision}),
        },
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    recheck_mutation(&s, &mut tx, context, permission).await?;
    tx.commit().await.map_err(unavailable)?;
    Ok(StatusCode::NO_CONTENT)
}

fn achievement_catalogue_error(error: catalog::Error) -> StatusCode {
    match error {
        catalog::Error::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        catalog::Error::ProvenanceConflict => StatusCode::CONFLICT,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    }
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
#[cfg(test)]
async fn mutate<A: AccountStateReader>(
    s: &Panel<A>,
    context: CheckContext,
    form: ChangeForm,
) -> Result<(), StatusCode> {
    mutate_with_rollback(s, context, form, None, None).await
}

async fn mutate_with_rollback<A: AccountStateReader>(
    s: &Panel<A>,
    context: CheckContext,
    form: ChangeForm,
    rollback_source: Option<&Source>,
    artifacts: Option<PublicationArtifacts>,
) -> Result<(), StatusCode> {
    let permission = match form.action.as_str() {
        "publish" | "rollback" => Permission::ActivateGameCatalogSnapshots,
        "visibility" | "visibility_kind" => Permission::ManageGameCatalogProfiles,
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
        if reviewed_revision(form.expected_rollback_token.as_deref())? != target.rollback_token {
            return Err(StatusCode::CONFLICT);
        }
        CatalogStore::validate_retained(&s.pool, &target.snapshot_id)
            .await
            .map_err(catalog_error)?;
        Some((source, target))
    } else {
        None
    };
    // Verify immutable artifacts off-lock. begin_mutation rechecks authority
    // after verification and serializes the pointer change with other publishers.
    let checked_commit = if let Some(PublicationArtifacts(check)) = artifacts
        && form.action == "publish"
    {
        authorize(s, context, Permission::ViewGameCatalogSnapshots).await?;
        authorize(s, context, permission).await?;
        if !s.enabled {
            return Err(StatusCode::NOT_FOUND);
        }
        if !context.mfa_verified {
            return Err(StatusCode::FORBIDDEN);
        }
        let commit: String =
            sqlx::query_scalar("SELECT source_commit FROM world_versions WHERE id=$1")
                .bind(form.version)
                .fetch_optional(&s.pool)
                .await
                .map_err(unavailable)?
                .ok_or(StatusCode::NOT_FOUND)?;
        if !check(commit.clone()).await {
            return Err(StatusCode::CONFLICT);
        }
        Some(commit)
    } else {
        None
    };
    let mut tx = begin_mutation(s, context, permission).await?;
    // begin_mutation holds the singleton lock through the head check and audit append.
    let head = legacy_head(&mut *tx).await?;
    let active = head.version;
    let version: Option<(String, String)> =
        sqlx::query_as("SELECT status,source_commit FROM world_versions WHERE id=$1")
            .bind(form.version)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
    let Some((status, source_commit)) = version else {
        return Err(StatusCode::NOT_FOUND);
    };
    if status != "ready" || checked_commit.is_some_and(|checked| checked != source_commit) {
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
    if catalog_snapshot.is_some()
        && !matches!(
            form.action.as_str(),
            "visibility" | "visibility_kind" | "rollback"
        )
    {
        return Err(StatusCode::CONFLICT);
    }
    let mut audit_action = format!("world.{}", form.action);
    let (target, before, after) = if let Some((source, target)) = rollback {
        // Recheck against the source high-water mark under the publication lock.
        if CatalogStore::rollback_target(&mut *tx, source, form.version)
            .await
            .map_err(catalog_error)?
            .as_ref()
            != Some(&target)
        {
            return Err(StatusCode::CONFLICT);
        }
        sqlx::query(
            "UPDATE world_catalog_publication
             SET configured_snapshot_id=COALESCE(configured_snapshot_id,snapshot_id),
                 snapshot_id=$1,rollback_selected=$2,rollback_token=uuidv7() WHERE singleton",
        )
        .bind(&target.snapshot_id)
        .bind(!target.restores_configured)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        if target.restores_configured {
            audit_action = "world.catalog.restored".into();
        }
        let after = json!({"snapshot_id":target.snapshot_id});
        (
            target.snapshot_id,
            json!({"snapshot_id":catalog_active}),
            after,
        )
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
    } else if form.action == "visibility_kind" {
        let current_catalog = catalog_snapshot.is_some() && catalog_snapshot == catalog_active;
        if active != Some(form.version) && !current_catalog {
            return Err(StatusCode::CONFLICT);
        }
        let kind = form
            .kind
            .as_deref()
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let kind = crate::canonical_kind(kind);
        crate::types::validate_label(kind, "kind").map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        // Only undecided records change: an earlier refusal stays a refusal.
        let shown = sqlx::query(
            "INSERT INTO world_visibility(kind,key,allowed)
             SELECT e.kind,e.key,true FROM world_entities e
             WHERE e.version_id=$1 AND e.kind=$2 AND e.publishable
               AND NOT EXISTS (SELECT FROM world_visibility v WHERE v.kind=e.kind AND v.key=e.key)
             ON CONFLICT(kind,key) DO NOTHING",
        )
        .bind(form.version)
        .bind(kind)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?
        .rows_affected();
        if shown == 0 {
            return Err(StatusCode::CONFLICT);
        }
        (
            form.version.to_string(),
            json!({"kind":kind}),
            json!({"kind":kind,"shown":shown}),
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
        let revision = reviewed_revision(form.row_revision.as_deref())?;
        let (before, after) = if form.action == "visibility" {
            let allowed = match form.allowed.as_deref() {
                Some("true") => true,
                Some("false") => false,
                _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
            };
            if allowed && !publishable {
                return Err(StatusCode::FORBIDDEN);
            }
            let before: Option<(Uuid, bool)> = sqlx::query_as(
                "SELECT revision,allowed FROM world_visibility WHERE kind=$1 AND key=$2 FOR UPDATE",
            )
            .bind(kind)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
            if before.map(|(revision, _)| revision) != revision {
                return Err(StatusCode::CONFLICT);
            }
            // A missing row cannot be locked. Refuse a concurrent first insert.
            let result = sqlx::query(
                "INSERT INTO world_visibility(kind,key,allowed) VALUES($1,$2,$3)
                 ON CONFLICT(kind,key) DO UPDATE SET allowed=EXCLUDED.allowed,updated_at=now()
                 WHERE world_visibility.revision=$4",
            )
            .bind(kind)
            .bind(key)
            .bind(allowed)
            .bind(revision)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            if result.rows_affected() == 0 {
                return Err(StatusCode::CONFLICT);
            }
            (json!(before.map(|(_, allowed)| allowed)), json!(allowed))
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
            let before: Option<(Uuid, String, String)> = sqlx::query_as(
                "SELECT revision,pl,en FROM world_admin_names WHERE kind=$1 AND key=$2 FOR UPDATE",
            )
            .bind(kind)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?;
            if before.as_ref().map(|(revision, _, _)| *revision) != revision {
                return Err(StatusCode::CONFLICT);
            }
            let result = sqlx::query(
                "INSERT INTO world_admin_names(kind,key,pl,en) VALUES($1,$2,$3,$4)
                 ON CONFLICT(kind,key) DO UPDATE SET pl=EXCLUDED.pl,en=EXCLUDED.en,updated_at=now()
                 WHERE world_admin_names.revision=$5",
            )
            .bind(kind)
            .bind(key)
            .bind(pl)
            .bind(en)
            .bind(revision)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            if result.rows_affected() == 0 {
                return Err(StatusCode::CONFLICT);
            }
            (
                json!(before.map(|(_, pl, en)| (pl, en))),
                json!({"pl":pl,"en":en}),
            )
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
            action: &audit_action,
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

#[cfg(test)]
mod pinned_import_tests {
    use super::*;
    use oteryn_admin::rbac::{AccountState, AccountStateUnavailable};
    use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
    use std::path::Path;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    #[derive(Clone)]
    struct Active;
    impl AccountStateReader for Active {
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

    fn panel(pool: PgPool) -> Panel<Active> {
        Panel {
            auth: Arc::new(Authorizer::new(pool.clone(), Active)),
            pool,
            enabled: true,
            pinned_directory: None,
        }
    }

    fn actor() -> CheckContext {
        CheckContext {
            account: Uuid::now_v7(),
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: None,
        }
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn config() -> ImportConfig {
        ImportConfig {
            mappings: vec![crate::ImportMapping {
                path_glob: "content/synthetic/*.json".into(),
                schema_file: "tools/content-schema/envelope.schema.json".into(),
                kind: "synthetic-entry".into(),
                key_field: "code".into(),
                records_pointer: "/payload".into(),
                schema_scope: crate::SchemaScope::Document,
                hidden_when_true: Vec::new(),
            }],
            ..ImportConfig::default()
        }
    }

    #[tokio::test]
    async fn pinned_import_invalid_renders_report_without_staging() -> TestResult {
        let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
        // A closed pool makes any attempt to write a staged version fail.
        pool.close().await;
        let result = validate_and_stage(&panel(pool), actor(), fixture("invalid"), Ok(config()))
            .await
            .map_err(|status| format!("unexpected import status {status}"))?;
        let response = render_import_result(ImportPage::new("en", String::new()), Ok(result));
        assert!(matches!(
            response
                .extensions()
                .get::<oteryn_web::observability::OperationFailure>(),
            Some(oteryn_web::observability::OperationFailure::ContentImport)
        ));
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains("Import rejected"));
        assert!(html.contains("content/synthetic/entries.json"));
        assert!(html.contains("/payload/0/weight"));
        assert!(!html.contains("/admin/world?version="));
        Ok(())
    }

    #[test]
    fn staging_error_marks_import_attempt_failed() {
        let response = render_import_result(
            ImportPage::new("en", String::new()),
            Err(StatusCode::SERVICE_UNAVAILABLE),
        );
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(matches!(
            response
                .extensions()
                .get::<oteryn_web::observability::OperationFailure>(),
            Some(oteryn_web::observability::OperationFailure::ContentImport)
        ));
    }

    #[derive(Clone)]
    struct ImportStaff(Option<oteryn_admin::web::StaffIdentity>);

    impl StaffSession for ImportStaff {
        async fn resolve(&self, _: &BrowserSession) -> Option<oteryn_admin::web::StaffIdentity> {
            self.0
        }
    }

    async fn check_import_post_guard(pool: &PgPool, account: Uuid) -> TestResult {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;

        const IMPORT: &str = "/admin/world/import";
        let app = |identity, pinned| {
            oteryn_admin::web::guarded(
                routes(pool.clone(), true, Active, None, false, pinned),
                pool.clone(),
                PanelConfig {
                    admin_panel: true,
                    host: "staff.test".into(),
                },
                ImportStaff(identity),
                Active,
                Permission::GameCatalogAccess,
            )
        };
        let identity = oteryn_admin::web::StaffIdentity {
            account,
            mfa_satisfied: true,
        };
        let configured = || Some(fixture("valid"));
        let request = || {
            Request::post(IMPORT)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
        };
        let router = app(Some(identity), configured());
        let response = router
            .clone()
            .oneshot(
                Request::get("/admin/world")
                    .header("host", "staff.test")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing cookie")?
            .to_owned();
        let html = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
        assert!(html.contains("href=\"/admin/world/import\""));
        let response = router
            .clone()
            .oneshot(
                Request::get(IMPORT)
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 64 * 1024).await?.to_vec())?;
        let csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|value| value.split('"').next())
            .ok_or("missing token")?;
        let submit = || request().header("cookie", &cookie);
        for (router, expected) in [
            (app(None, configured()), StatusCode::SEE_OTHER),
            (
                app(
                    Some(oteryn_admin::web::StaffIdentity {
                        mfa_satisfied: false,
                        ..identity
                    }),
                    configured(),
                ),
                StatusCode::FORBIDDEN,
            ),
            (app(Some(identity), None), StatusCode::NOT_FOUND),
        ] {
            let response = router
                .oneshot(submit().header("x-csrf-token", csrf).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), expected);
        }

        let response = router
            .clone()
            .oneshot(submit().body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let oversized = "a".repeat(oteryn_web::MAX_BODY_BYTES);
        for request in [
            submit()
                .header("x-csrf-token", csrf)
                .body(Body::from(format!("pad={oversized}")))?,
            submit()
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={csrf}&pad={oversized}")))?,
        ] {
            let response = router.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        }

        sqlx::query(
            "DELETE FROM role_permissions WHERE permission='game_catalog.snapshots.import'",
        )
        .execute(pool)
        .await?;
        let response = router
            .clone()
            .oneshot(submit().header("x-csrf-token", csrf).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = router
            .oneshot(
                Request::get("/admin/world")
                    .header("host", "staff.test")
                    .header("cookie", cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
        assert!(!html.contains("href=\"/admin/world/import\""));
        let versions: i64 = sqlx::query_scalar("SELECT count(*) FROM world_versions")
            .fetch_one(pool)
            .await?;
        assert_eq!(versions, 4);
        Ok(())
    }

    #[tokio::test]
    async fn postgres_stage_and_activation_require_separate_permissions() -> TestResult {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("pinned_import_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let search_path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(search_path))
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let actor = actor();
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(actor.account)
            .execute(&pool)
            .await?;
        sqlx::query(
            "DELETE FROM role_permissions WHERE permission='game_catalog.snapshots.activate'",
        )
        .execute(&pool)
        .await?;

        let panel = panel(pool.clone());
        let store = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
        let rejected = validate_and_stage(&panel, actor, fixture("invalid"), Ok(config()))
            .await
            .map_err(|status| format!("unexpected import status {status}"))?;
        assert!(rejected.is_err());
        let versions: i64 =
            sqlx::query_scalar("SELECT count(*) FROM world_versions WHERE status != 'failed'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(versions, 0);
        let rejected_id = sqlx::query_scalar("SELECT id FROM world_versions WHERE status='failed'")
            .fetch_one(&pool)
            .await?;
        let rejected_report = store
            .import_report(rejected_id)
            .await?
            .ok_or("missing rejection")?;
        assert_eq!(rejected_report.document_count, 0);
        assert_eq!(rejected_report.errors[0].pointer, "/payload/0/weight");

        let malformed_config = serde_json::from_str("{");
        assert_eq!(
            validate_and_stage(&panel, actor, fixture("valid"), malformed_config).await,
            Err(StatusCode::SERVICE_UNAVAILABLE),
        );

        // Force failure after all entity writes to prove the audit write and staging
        // roll back together and the separate failure record survives.
        sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT test_reject_stage CHECK (action <> 'world.import.staged') NOT VALID")
            .execute(&pool)
            .await?;
        assert_eq!(
            validate_and_stage(&panel, actor, fixture("valid"), Ok(config())).await,
            Err(StatusCode::SERVICE_UNAVAILABLE),
        );
        let failures: Vec<String> = sqlx::query_scalar(
            "SELECT errors->0->>'message' FROM world_versions WHERE status='failed'",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(failures.len(), 3);
        assert!(
            failures
                .iter()
                .any(|message| message == "pinned configuration could not be decoded")
        );
        assert!(
            failures
                .iter()
                .any(|message| message == "staging transaction failed")
        );
        let entities: i64 = sqlx::query_scalar("SELECT count(*) FROM world_entities")
            .fetch_one(&pool)
            .await?;
        assert_eq!(entities, 0);
        sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT test_reject_stage")
            .execute(&pool)
            .await?;

        let submit = || validate_and_stage(&panel, actor, fixture("valid"), Ok(config()));
        let (first, concurrent) = tokio::join!(submit(), submit());
        let report = first
            .map_err(|status| format!("unexpected import status {status}"))?
            .map_err(|issues| format!("unexpected validation errors: {issues:?}"))?;
        assert_eq!(concurrent, Ok(Ok(report.clone())));
        assert_eq!(report.document_count, 2);
        assert_eq!(
            store.import_report(report.version_id).await?,
            Some(report.clone())
        );
        assert_eq!(store.active_version_id().await?, None);

        let replay = submit().await;
        assert_eq!(replay, Ok(Ok(report.clone())));
        let staged: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE action = 'world.import.staged'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(staged, 1);
        let ready: i64 =
            sqlx::query_scalar("SELECT count(*) FROM world_versions WHERE status='ready'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(ready, 1);

        // The reviewed form carries the legacy head it was rendered against.
        let head = legacy_head(&pool)
            .await
            .map_err(|status| status.to_string())?;
        let publication_id = Uuid::now_v7();
        let publish = || ChangeForm {
            action: "publish".into(),
            version: report.version_id,
            expected_rollback_token: None,
            expected_active: Some(head.version.map(|v| v.to_string()).unwrap_or_default()),
            expected_revision: Some(head.revision),
            publication_id: Some(publication_id),
            row_revision: None,
            kind: None,
            key: None,
            allowed: None,
            pl: None,
            en: None,
        };
        assert_eq!(
            mutate(&panel, actor, publish()).await,
            Err(StatusCode::FORBIDDEN)
        );
        assert_eq!(store.active_version_id().await?, None);
        sqlx::query("INSERT INTO role_permissions(role_id, permission) SELECT id,'game_catalog.snapshots.activate' FROM roles WHERE key='platform_admin'")
            .execute(&pool)
            .await?;
        let artifacts = PublicationArtifacts(|commit| {
            Box::pin(async move {
                assert_eq!(commit, PINNED_GAME_COMMIT);
                false
            })
        });
        assert_eq!(
            mutate_with_rollback(&panel, actor, publish(), None, Some(artifacts)).await,
            Err(StatusCode::CONFLICT)
        );
        assert_eq!(store.active_version_id().await?, None);
        let artifacts =
            PublicationArtifacts(|commit| Box::pin(async move { commit == PINNED_GAME_COMMIT }));
        mutate_with_rollback(&panel, actor, publish(), None, Some(artifacts))
            .await
            .map_err(|status| format!("publish failed: {status}"))?;
        assert_eq!(store.active_version_id().await?, Some(report.version_id));

        check_import_post_guard(&pool, actor.account).await?;

        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
        Ok(())
    }
}
