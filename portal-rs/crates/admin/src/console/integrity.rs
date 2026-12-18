//! Platform-only case records, watchlist history and audited login evidence.
use super::*;
use axum::extract::{DefaultBodyLimit, Path};
use axum::http::{header, request::Parts};
use axum::routing::post;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use time::OffsetDateTime;

const ROOT: &str = "/console/integrity";
pub(super) const MANAGE: Permission = Permission::AdminIntegrityManage;
const SENSITIVE: Permission = Permission::AdminIntegritySensitive;
const INVALID: StatusCode = StatusCode::BAD_REQUEST;
const MISSING: StatusCode = StatusCode::NOT_FOUND;
const CONFLICT: StatusCode = StatusCode::CONFLICT;
type Result<T> = std::result::Result<T, StatusCode>;

#[derive(Clone)]
struct Integrity {
    pool: PgPool,
    console: bool,
    control: bool,
    flags: bool,
}

pub(super) fn routes(pool: PgPool, console: bool) -> Router {
    Integrity {
        pool,
        console,
        control: control_enabled(),
        flags: account_flags_enabled(),
    }
    .router()
}

/// Account flags from active integrity rules, off by default. A flag only marks the
/// account (owner decision 2026-12-16); nothing outside this console reads it.
pub(crate) fn account_flags_enabled() -> bool {
    std::env::var("OTERYN_ADMIN_INTEGRITY_FLAGS").as_deref() == Ok("true")
}

const FLAGS: &str = "/console/integrity/flags";

impl Integrity {
    fn router(self) -> Router {
        let router = if self.flags {
            Router::new()
                .route(FLAGS, get(flags))
                .route("/console/integrity/flags/{id}", post(clear_flag))
        } else {
            Router::new()
        };
        router
            .route(ROOT, get(cases).post(open))
            .route("/console/integrity/cases/{id}", get(case).post(change_case))
            .route(
                "/console/integrity/watchlist",
                get(watchlist).post(add_watch),
            )
            .route("/console/integrity/watchlist/{id}", post(change_watch))
            .route("/console/integrity/accounts/{id}", get(sensitive))
            .layer(DefaultBodyLimit::max(16 * 1024))
            .with_state(self)
    }
}

fn control_enabled() -> bool {
    crate::control::Config::from_env().enabled
}

impl Integrity {
    fn enabled(&self) -> Result<()> {
        if self.console && self.control {
            Ok(())
        } else {
            Err(MISSING)
        }
    }

    async fn transaction(
        &self,
        actor: CheckContext,
        permission: Permission,
        subjects: &[Uuid],
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>> {
        self.enabled()?;
        let auth = rbac::Authorizer::new(
            self.pool.clone(),
            web::PortalIdentity::configured(self.pool.clone()),
        );
        let mut tx = self.pool.begin().await.map_err(storage)?;
        rbac::mutation_budget(&mut tx).await.map_err(storage)?;
        rbac::authorize_mutation(
            &mut tx,
            subjects,
            &auth,
            actor,
            &[Permission::Access, permission],
        )
        .await
        .map_err(|error| match error {
            rbac::Error::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::FORBIDDEN,
        })?;
        Ok(tx)
    }
}

impl axum::extract::FromRequestParts<Integrity> for Integrity {
    type Rejection = StatusCode;

    async fn from_request_parts(_: &mut Parts, state: &Integrity) -> Result<Self> {
        state.enabled()?;
        Ok(state.clone())
    }
}

fn storage(_: impl std::fmt::Debug) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

fn bounded(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 2000
        || value.chars().any(|ch| ch.is_control() && ch != '\n')
    {
        return Err(INVALID);
    }
    Ok(value)
}

fn identifier(value: &str) -> Result<&str> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return Err(INVALID);
    }
    Ok(value)
}

fn subject(value: &str) -> Result<String> {
    match value.split_once(':') {
        Some(("account", id)) => Ok(format!(
            "account:{}",
            id.parse::<Uuid>().map_err(|_| INVALID)?
        )),
        Some(("character", id)) if super::players::valid_character_id(id) => {
            Ok(format!("character:{id}"))
        }
        _ => Err(INVALID),
    }
}

fn watch_term(reason: &str, days: &str) -> Result<(String, i32)> {
    let days = days.parse::<i32>().map_err(|_| INVALID)?;
    if !(1..=90).contains(&days) {
        return Err(INVALID);
    }
    Ok((
        bounded(&oteryn_web::normalize_textarea(reason))?.to_owned(),
        days,
    ))
}

async fn audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: CheckContext,
    action: &'static str,
    target: &str,
    details: Value,
) -> Result<()> {
    crate::audit::append(
        tx,
        crate::audit::Entry {
            context: crate::audit::AuditContext {
                actor: Some(actor.account),
                request_id: Uuid::now_v7(),
            },
            action,
            target,
            before: Value::Null,
            after: details,
        },
    )
    .await
    .map(|_| ())
    .map_err(storage)
}

// The RBAC writer fence serializes the lookup and insert with the mutation.
async fn replay(
    tx: &mut PgConnection,
    actor: CheckContext,
    submission: Uuid,
    route: &str,
    form: &impl Serialize,
) -> Result<Option<Response>> {
    let digest = mutation_digest(route, form)?;
    let receipt: Option<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT fingerprint, location FROM admin_integrity_mutation_receipts
         WHERE actor=$1 AND submission=$2",
    )
    .bind(actor.account)
    .bind(submission)
    .fetch_optional(tx)
    .await
    .map_err(storage)?;
    receipt
        .map(|(saved, location)| {
            if saved != digest {
                return Err(CONFLICT);
            }
            Ok(redirect(&location))
        })
        .transpose()
}

fn mutation_digest(route: &str, form: &impl Serialize) -> Result<[u8; 32]> {
    let payload = serde_json::to_vec(&(route, form)).map_err(storage)?;
    Ok(Sha256::digest(payload).into())
}

async fn finish_mutation(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    actor: CheckContext,
    submission: Uuid,
    route: &str,
    form: &impl Serialize,
    location: &str,
) -> Result<Response> {
    sqlx::query(
        "INSERT INTO admin_integrity_mutation_receipts(actor,submission,fingerprint,location)
         VALUES($1,$2,$3,$4)",
    )
    .bind(actor.account)
    .bind(submission)
    .bind(mutation_digest(route, form)?.as_slice())
    .bind(location)
    .execute(&mut *tx)
    .await
    .map_err(storage)?;
    tx.commit().await.map_err(storage)?;
    Ok(redirect(location))
}

pub(super) fn submission_id() -> Uuid {
    Uuid::now_v7()
}

fn redirect(path: &str) -> Response {
    Redirect::to(path).into_response()
}

fn page(template: &impl Template) -> Response {
    let mut response = oteryn_web::render(template);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

async fn csrf(session: &BrowserSession) -> Result<String> {
    session.csrf_token().await.map_err(storage)
}

#[derive(sqlx::FromRow)]
struct Case {
    id: Uuid,
    subject: String,
    summary: String,
    assignee: Option<Uuid>,
    outcome: Option<String>,
    alert_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct Entry {
    id: Uuid,
    actor: Uuid,
    kind: String,
    value: String,
    created_at: OffsetDateTime,
}

impl Entry {
    fn label(&self) -> &'static str {
        match self.kind.as_str() {
            "account" => "integrity-entry-account",
            "character" => "integrity-entry-character",
            "world" => "integrity-world",
            "receipt" => "integrity-entry-receipt",
            "analytics" => "integrity-entry-analytics",
            _ => "integrity-entry-note",
        }
    }

    fn link(&self) -> String {
        match self.kind.as_str() {
            "account" => format!("/admin/players/{}", self.value),
            "character" => format!("/admin/console/players?character={}", self.value),
            "world" => format!("/console/worlds?target={}", self.value),
            "receipt" => format!("/console/commands/{}", self.value),
            "analytics" => self.value.clone(),
            _ => String::new(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Filters {
    state: Option<String>,
    assignee: Option<String>,
    subject: Option<String>,
    before: Option<Uuid>,
    lang: Option<String>,
}

#[derive(Template)]
#[template(
    path = "admin/integrity_cases.html",
    config = "src/console/templates/askama.toml"
)]
struct Cases {
    rows: Vec<Case>,
    csrf: String,
    filters: Filters,
    next: Option<String>,
    lang: &'static str,
}

async fn cases(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(filters): Query<Filters>,
) -> Result<Response> {
    let lang = locale::select(filters.lang.as_deref(), &headers).ok_or(INVALID)?;
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    let closed = match filters.state.as_deref() {
        None | Some("") => None,
        Some("open") => Some(false),
        Some("closed") => Some(true),
        _ => return Err(INVALID),
    };
    let assignee = filters
        .assignee
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::parse::<Uuid>)
        .transpose()
        .map_err(|_| INVALID)?;
    let subject = filters
        .subject
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(subject)
        .transpose()?;
    let mut rows: Vec<Case> = sqlx::query_as(
        "SELECT id,subject,summary,assignee,outcome,alert_id FROM admin_integrity_cases
        WHERE ($1::boolean IS NULL OR (closed_at IS NOT NULL)=$1)
        AND ($2::uuid IS NULL OR assignee=$2) AND ($3::text IS NULL OR subject=$3)
        AND ($4::uuid IS NULL OR id<$4) ORDER BY id DESC LIMIT 201",
    )
    .bind(closed)
    .bind(assignee)
    .bind(&subject)
    .bind(filters.before)
    .fetch_all(&mut *tx)
    .await
    .map_err(storage)?;
    let next = if rows.len() > 200 {
        rows.pop();
        rows.last()
            .map(|row| {
                serde_urlencoded::to_string([
                    ("state", filters.state.clone().unwrap_or_default()),
                    ("assignee", filters.assignee.clone().unwrap_or_default()),
                    ("subject", filters.subject.clone().unwrap_or_default()),
                    ("before", row.id.to_string()),
                    ("lang", lang.to_owned()),
                ])
                .map_err(storage)
            })
            .transpose()?
    } else {
        None
    };
    let view = Cases {
        rows,
        next,
        csrf: csrf(&session).await?,
        filters,
        lang,
    };
    audit(
        &mut tx,
        actor,
        "console.integrity.cases.viewed",
        ROOT,
        json!({"closed":closed,"assignee":assignee,"subject":subject,"before":view.filters.before}),
    )
    .await?;
    tx.commit().await.map_err(storage)?;
    Ok(page(&view))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Open {
    #[serde(skip_serializing)]
    _csrf: String,
    #[serde(skip_serializing)]
    submission: Uuid,
    subject: String,
    summary: String,
    alert_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lang: Option<String>,
}

async fn open(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Extension(_): Extension<oteryn_web::csrf::Verified>,
    Query(query): Query<locale::LocaleQuery>,
    Form(form): Form<Open>,
) -> Result<Response> {
    let suffix = locale_suffix(form.lang.as_deref().or(query.lang.as_deref()))?;
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    if let Some(response) = replay(&mut tx, actor, form.submission, ROOT, &form).await? {
        return Ok(response);
    }
    let subject = subject(&form.subject)?;
    if let Some(alert_id) = form.alert_id {
        super::integrity_rules::authorize_case_alert(&state.pool, &mut tx, actor, alert_id).await?;
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO admin_integrity_cases(subject,summary,alert_id) VALUES($1,$2,$3) RETURNING id",
    )
    .bind(&subject)
    .bind(bounded(&oteryn_web::normalize_textarea(&form.summary))?.to_owned())
    .bind(form.alert_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(storage)?;
    audit(
        &mut tx,
        actor,
        "console.integrity.case.opened",
        &subject,
        form.alert_id.map_or_else(
            || json!({"case_id":id}),
            |alert_id| json!({"case_id":id,"alert_id":alert_id}),
        ),
    )
    .await?;
    let location = format!("{ROOT}/cases/{id}{suffix}");
    finish_mutation(tx, actor, form.submission, ROOT, &form, &location).await
}

#[derive(Template)]
#[template(
    path = "admin/integrity_case.html",
    config = "src/console/templates/askama.toml"
)]
struct CaseDetail {
    case: Case,
    entries: Vec<Entry>,
    next: Option<Uuid>,
    csrf: String,
    lang: &'static str,
}

impl CaseDetail {
    fn account(&self) -> Option<&str> {
        self.case.subject.strip_prefix("account:")
    }
}

async fn case(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Query(history): Query<History>,
) -> Result<Response> {
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    let case: Case = sqlx::query_as(
        "SELECT id,subject,summary,assignee,outcome,alert_id FROM admin_integrity_cases WHERE id=$1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(storage)?
    .ok_or(MISSING)?;
    let mut entries: Vec<Entry> = sqlx::query_as(
        "SELECT id,actor,kind,value,created_at FROM admin_integrity_case_entries
         WHERE case_id=$1 AND ($2::uuid IS NULL OR id<$2) ORDER BY id DESC LIMIT 201",
    )
    .bind(id)
    .bind(history.before)
    .fetch_all(&mut *tx)
    .await
    .map_err(storage)?;
    let next = if entries.len() > 200 {
        entries.pop();
        entries.last().map(|entry| entry.id)
    } else {
        None
    };
    let view = CaseDetail {
        case,
        entries,
        next,
        csrf: csrf(&session).await?,
        lang: locale::select(history.lang.as_deref(), &headers).ok_or(INVALID)?,
    };
    audit(
        &mut tx,
        actor,
        "console.integrity.case.viewed",
        &view.case.subject,
        json!({"case_id":id,"before":history.before}),
    )
    .await?;
    tx.commit().await.map_err(storage)?;
    Ok(page(&view))
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum CaseChange {
    Assign {
        #[serde(skip_serializing)]
        _csrf: String,
        #[serde(skip_serializing)]
        submission: Uuid,
        assignee: Uuid,
    },
    Entry {
        #[serde(skip_serializing)]
        _csrf: String,
        #[serde(skip_serializing)]
        submission: Uuid,
        kind: String,
        value: String,
    },
    Close {
        #[serde(skip_serializing)]
        _csrf: String,
        #[serde(skip_serializing)]
        submission: Uuid,
        outcome: String,
    },
}

#[test]
fn multiline_evidence_normalizes_browser_newlines() {
    assert_eq!(evidence("note", "a\r\nb").as_deref(), Ok("a\nb"));
}

fn evidence(kind: &str, value: &str) -> Result<String> {
    let normalized = oteryn_web::normalize_textarea(value);
    let value = bounded(&normalized)?;
    match kind {
        "note" => Ok(value.to_owned()),
        "character" if super::players::valid_character_id(value) => Ok(value.to_owned()),
        "world" => Ok(identifier(value)?.to_owned()),
        "account" | "receipt" => Ok(value.parse::<Uuid>().map_err(|_| INVALID)?.to_string()),
        "analytics" if value.starts_with("/console/reports/") => {
            let (report, query) = value
                .trim_start_matches("/console/reports/")
                .split_once('?')
                .ok_or(INVALID)?;
            if !super::analytics::Analytics::ALL
                .iter()
                .any(|form| form.id() == report)
            {
                return Err(INVALID);
            }
            #[derive(Deserialize, serde::Serialize)]
            #[serde(deny_unknown_fields)]
            struct AnalyticsLink {
                request: Uuid,
                lang: Option<String>,
            }
            let query: AnalyticsLink = serde_urlencoded::from_str(query).map_err(|_| INVALID)?;
            if query.request.get_version_num() != 7
                || query
                    .lang
                    .as_deref()
                    .is_some_and(|lang| !matches!(lang, "en" | "pl"))
            {
                return Err(INVALID);
            }
            Ok(format!(
                "/console/reports/{report}?{}",
                serde_urlencoded::to_string(query).map_err(|_| INVALID)?
            ))
        }
        _ => Err(INVALID),
    }
}

async fn change_case(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Extension(_): Extension<oteryn_web::csrf::Verified>,
    Path(id): Path<Uuid>,
    Query(query): Query<locale::LocaleQuery>,
    Form(change): Form<CaseChange>,
) -> Result<Response> {
    let assignee = match &change {
        CaseChange::Assign { assignee, .. } => Some(*assignee),
        _ => None,
    };
    let mut tx = state
        .transaction(actor, MANAGE, assignee.as_slice())
        .await?;
    let submission = match &change {
        CaseChange::Assign { submission, .. }
        | CaseChange::Entry { submission, .. }
        | CaseChange::Close { submission, .. } => *submission,
    };
    let route = format!("{ROOT}/cases/{id}");
    let suffix = locale_suffix(query.lang.as_deref())?;
    let location = format!("{route}{suffix}");
    if let Some(response) = replay(&mut tx, actor, submission, &route, &change).await? {
        return Ok(response);
    }
    let (subject, closed): (String, bool) = sqlx::query_as(
        "SELECT subject,closed_at IS NOT NULL FROM admin_integrity_cases WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(storage)?
    .ok_or(MISSING)?;
    require_open(closed)?;
    let (action, details) = match &change {
        CaseChange::Assign { assignee, .. } => {
            let auth = rbac::Authorizer::new(
                state.pool.clone(),
                web::PortalIdentity::configured(state.pool.clone()),
            );
            auth.check_subject_in(&mut tx, *assignee, MANAGE)
                .await
                .map_err(|error| match error {
                    rbac::Error::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
                    _ => INVALID,
                })?;
            let changed = sqlx::query("UPDATE admin_integrity_cases SET assignee=$2
                WHERE id=$1 AND assignee IS DISTINCT FROM $2 AND EXISTS(SELECT 1 FROM accounts WHERE id=$2)")
                .bind(id).bind(assignee).execute(&mut *tx).await.map_err(storage)?;
            if changed.rows_affected() == 0 {
                return Err(CONFLICT);
            }
            (
                "console.integrity.case.assigned",
                json!({"case_id":id,"assignee":assignee}),
            )
        }
        CaseChange::Entry { kind, value, .. } => {
            let value = evidence(kind, value)?;
            let entry: Uuid = sqlx::query_scalar("INSERT INTO admin_integrity_case_entries(case_id,actor,kind,value) VALUES($1,$2,$3,$4) RETURNING id")
                .bind(id).bind(actor.account).bind(kind).bind(value).fetch_one(&mut *tx).await.map_err(storage)?;
            (
                "console.integrity.case.entry_added",
                json!({"case_id":id,"entry_id":entry,"kind":kind}),
            )
        }
        CaseChange::Close { outcome, .. } => {
            sqlx::query("UPDATE admin_integrity_cases SET outcome=$2,closed_at=clock_timestamp() WHERE id=$1")
                .bind(id).bind(bounded(&oteryn_web::normalize_textarea(outcome))?.to_owned()).execute(&mut *tx).await.map_err(storage)?;
            ("console.integrity.case.closed", json!({"case_id":id}))
        }
    };
    audit(&mut tx, actor, action, &subject, details).await?;
    finish_mutation(tx, actor, submission, &route, &change, &location).await
}

fn require_open(closed: bool) -> Result<()> {
    if closed { Err(CONFLICT) } else { Ok(()) }
}

#[derive(sqlx::FromRow)]
struct Watch {
    id: Uuid,
    subject: String,
    reason: String,
    expires_at: OffsetDateTime,
    ended_reason: Option<String>,
    renewed: bool,
    active: bool,
}

#[derive(Template)]
#[template(
    path = "admin/integrity_watchlist.html",
    config = "src/console/templates/askama.toml"
)]
struct Watchlist {
    rows: Vec<Watch>,
    csrf: String,
    next: Option<Uuid>,
    lang: &'static str,
}

#[derive(Deserialize)]
struct History {
    before: Option<Uuid>,
    lang: Option<String>,
}

fn locale_suffix(lang: Option<&str>) -> Result<&'static str> {
    match lang {
        Some("en") => Ok("?lang=en"),
        Some("pl") => Ok("?lang=pl"),
        None => Ok(""),
        _ => Err(INVALID),
    }
}

async fn watchlist(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(history): Query<History>,
) -> Result<Response> {
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    let mut rows: Vec<Watch> = sqlx::query_as("SELECT w.id,w.subject,w.reason,w.expires_at,w.ended_reason,
        EXISTS(SELECT 1 FROM admin_integrity_watchlist r WHERE r.renewed_from=w.id) AS renewed,
        ended_at IS NULL AND expires_at>statement_timestamp() AS active
        FROM admin_integrity_watchlist w WHERE ($1::uuid IS NULL OR w.id<$1) ORDER BY w.id DESC LIMIT 201")
        .bind(history.before).fetch_all(&mut *tx).await.map_err(storage)?;
    let next = if rows.len() > 200 {
        rows.pop();
        rows.last().map(|row| row.id)
    } else {
        None
    };
    let view = Watchlist {
        rows,
        next,
        csrf: csrf(&session).await?,
        lang: locale::select(history.lang.as_deref(), &headers).ok_or(INVALID)?,
    };
    audit(
        &mut tx,
        actor,
        "console.integrity.watchlist.viewed",
        ROOT,
        json!({"before":history.before}),
    )
    .await?;
    tx.commit().await.map_err(storage)?;
    Ok(page(&view))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AddWatch {
    #[serde(skip_serializing)]
    _csrf: String,
    #[serde(skip_serializing)]
    submission: Uuid,
    subject: String,
    reason: String,
    days: String,
}

async fn insert_watch(
    tx: &mut PgConnection,
    subject: &str,
    reason: &str,
    days: i32,
    previous: Option<Uuid>,
) -> Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO admin_integrity_watchlist(subject,reason,started_at,expires_at,renewed_from)
        SELECT $1,$2,t,t+make_interval(hours => $3*24),$4 FROM (SELECT clock_timestamp() t) stamp
        WHERE NOT EXISTS (SELECT 1 FROM admin_integrity_watchlist
                          WHERE subject=$1 AND ended_at IS NULL AND expires_at>t)
        RETURNING id",
    )
    .bind(subject)
    .bind(reason)
    .bind(days)
    .bind(previous)
    .fetch_optional(tx)
    .await
    .map_err(storage)?
    .ok_or(CONFLICT)
}

async fn add_watch(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Extension(_): Extension<oteryn_web::csrf::Verified>,
    Query(query): Query<locale::LocaleQuery>,
    Form(form): Form<AddWatch>,
) -> Result<Response> {
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    let route = "/console/integrity/watchlist";
    let suffix = locale_suffix(query.lang.as_deref())?;
    let location = format!("{route}{suffix}");
    if let Some(response) = replay(&mut tx, actor, form.submission, route, &form).await? {
        return Ok(response);
    }
    let subject = subject(&form.subject)?;
    let (reason, days) = watch_term(&form.reason, &form.days)?;
    let id = insert_watch(&mut tx, &subject, &reason, days, None).await?;
    audit(
        &mut tx,
        actor,
        "console.integrity.watch.added",
        &subject,
        json!({"watch_id":id}),
    )
    .await?;
    finish_mutation(tx, actor, form.submission, route, &form, &location).await
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum WatchChange {
    Renew {
        #[serde(skip_serializing)]
        _csrf: String,
        #[serde(skip_serializing)]
        submission: Uuid,
        reason: String,
        days: String,
    },
    End {
        #[serde(skip_serializing)]
        _csrf: String,
        #[serde(skip_serializing)]
        submission: Uuid,
        reason: String,
    },
}

fn active(expires: OffsetDateTime, ended: bool, now: OffsetDateTime) -> bool {
    !ended && expires > now
}

async fn change_watch(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Extension(_): Extension<oteryn_web::csrf::Verified>,
    Path(id): Path<Uuid>,
    Query(query): Query<locale::LocaleQuery>,
    Form(change): Form<WatchChange>,
) -> Result<Response> {
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    let submission = match &change {
        WatchChange::Renew { submission, .. } | WatchChange::End { submission, .. } => *submission,
    };
    let watchlist = "/console/integrity/watchlist";
    let route = format!("{watchlist}/{id}");
    let suffix = locale_suffix(query.lang.as_deref())?;
    let location = format!("{watchlist}{suffix}");
    if let Some(response) = replay(&mut tx, actor, submission, &route, &change).await? {
        return Ok(response);
    }
    let (subject, old_reason, expires, ended): (String, String, OffsetDateTime, bool) =
        sqlx::query_as("SELECT subject,reason,expires_at,ended_at IS NOT NULL FROM admin_integrity_watchlist WHERE id=$1 FOR UPDATE")
        .bind(id).fetch_optional(&mut *tx).await.map_err(storage)?.ok_or(MISSING)?;
    let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await
        .map_err(storage)?;
    let (action, details) = match &change {
        WatchChange::Renew { reason, days, .. } => {
            let (reason, days) = watch_term(reason, days)?;
            let renewed: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM admin_integrity_watchlist WHERE renewed_from=$1)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(storage)?;
            if ended || renewed || reason == old_reason {
                return Err(CONFLICT);
            }
            if active(expires, ended, now) {
                end_watch(&mut tx, id, &reason, now).await?;
            }
            let next = insert_watch(&mut tx, &subject, &reason, days, Some(id)).await?;
            (
                "console.integrity.watch.renewed",
                json!({"watch_id":id,"renewed_id":next}),
            )
        }
        WatchChange::End { reason, .. } => {
            let normalized = oteryn_web::normalize_textarea(reason);
            let reason = bounded(&normalized)?;
            if !active(expires, ended, now) {
                return Err(CONFLICT);
            }
            end_watch(&mut tx, id, reason, now).await?;
            ("console.integrity.watch.ended", json!({"watch_id":id}))
        }
    };
    audit(&mut tx, actor, action, &subject, details).await?;
    finish_mutation(tx, actor, submission, &route, &change, &location).await
}

async fn end_watch(
    tx: &mut PgConnection,
    id: Uuid,
    reason: &str,
    now: OffsetDateTime,
) -> Result<()> {
    sqlx::query("UPDATE admin_integrity_watchlist SET ended_at=$2,ended_reason=$3 WHERE id=$1")
        .bind(id)
        .bind(now)
        .bind(reason)
        .execute(tx)
        .await
        .map_err(storage)?;
    Ok(())
}

pub(super) async fn visible(pool: &PgPool, actor: CheckContext, console: bool) -> bool {
    console
        && control_enabled()
        && rbac::Authorizer::new(pool.clone(), web::PortalIdentity::configured(pool.clone()))
            .check(actor, MANAGE)
            .await
            .is_ok()
}

pub(crate) async fn sensitive_visible(pool: &PgPool, actor: CheckContext) -> bool {
    std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() == Ok("true")
        && control_enabled()
        && rbac::Authorizer::new(pool.clone(), web::PortalIdentity::configured(pool.clone()))
            .check(actor, SENSITIVE)
            .await
            .is_ok()
}

pub(crate) enum WatchBadge {
    Hidden,
    Watched,
    Unavailable,
}

impl WatchBadge {
    pub(crate) fn label(self, lang: &str) -> Option<String> {
        match self {
            Self::Hidden => None,
            Self::Watched => Some(super::text(lang, "integrity-watchlisted")),
            Self::Unavailable => Some(super::text(lang, "integrity-watch-unavailable")),
        }
    }
}

pub(crate) async fn watch_badge(pool: &PgPool, actor: CheckContext, subject: &str) -> WatchBadge {
    let state = Integrity {
        pool: pool.clone(),
        console: std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() == Ok("true"),
        control: control_enabled(),
        flags: account_flags_enabled(),
    };
    match read_watch_badge(&state, actor, subject).await {
        Ok(true) => WatchBadge::Watched,
        Err(StatusCode::SERVICE_UNAVAILABLE) => WatchBadge::Unavailable,
        Ok(false) | Err(_) => WatchBadge::Hidden,
    }
}

async fn read_watch_badge(state: &Integrity, actor: CheckContext, subject: &str) -> Result<bool> {
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    let rows = sqlx::query_as::<_, (OffsetDateTime, bool, OffsetDateTime)>(
        "SELECT expires_at,ended_at IS NOT NULL,statement_timestamp()
         FROM admin_integrity_watchlist
         WHERE subject=$1 AND ended_at IS NULL AND expires_at>statement_timestamp() LIMIT 1",
    )
    .bind(subject)
    .fetch_optional(&mut *tx)
    .await
    .map_err(storage)?;
    audit(
        &mut tx,
        actor,
        "console.integrity.watch.badge_viewed",
        subject,
        Value::Null,
    )
    .await?;
    tx.commit().await.map_err(storage)?;
    Ok(rows.is_some_and(|(expires, ended, now)| active(expires, ended, now)))
}

/// Label for open integrity flags on the staff account page, or `None` when hidden.
pub(crate) async fn flag_badge(
    pool: &PgPool,
    actor: CheckContext,
    account: Uuid,
    lang: &str,
) -> Option<String> {
    let state = Integrity {
        pool: pool.clone(),
        console: std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() == Ok("true"),
        control: control_enabled(),
        flags: account_flags_enabled(),
    };
    match read_flag_badge(&state, actor, account).await {
        Ok(true) => Some(super::text(lang, "integrity-flagged")),
        Err(StatusCode::SERVICE_UNAVAILABLE) => {
            Some(super::text(lang, "integrity-flag-unavailable"))
        }
        Ok(false) | Err(_) => None,
    }
}

async fn read_flag_badge(state: &Integrity, actor: CheckContext, account: Uuid) -> Result<bool> {
    if !state.flags {
        return Err(MISSING);
    }
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    let open: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM admin_integrity_account_flags
         WHERE account_id=$1 AND cleared_at IS NULL)",
    )
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .map_err(storage)?;
    audit(
        &mut tx,
        actor,
        "console.integrity.flag.badge_viewed",
        &format!("account:{account}"),
        Value::Null,
    )
    .await?;
    tx.commit().await.map_err(storage)?;
    Ok(open)
}

#[cfg(test)]
pub(super) fn flags_test_router(pool: PgPool, flags: bool) -> Router {
    Integrity {
        pool,
        console: true,
        control: true,
        flags,
    }
    .router()
}

#[cfg(test)]
pub(super) async fn test_flag_badge(
    pool: &PgPool,
    actor: CheckContext,
    account: Uuid,
    flags: bool,
) -> Result<bool> {
    let state = Integrity {
        pool: pool.clone(),
        console: true,
        control: true,
        flags,
    };
    read_flag_badge(&state, actor, account).await
}

#[derive(sqlx::FromRow)]
struct Flag {
    id: Uuid,
    account_id: Uuid,
    rule_name: String,
    version: i32,
    window_start: OffsetDateTime,
    evaluation_id: Uuid,
    flagged_at: OffsetDateTime,
    cleared_at: Option<OffsetDateTime>,
    cleared_reason: Option<String>,
}

#[derive(Template)]
#[template(
    path = "admin/integrity_flags.html",
    config = "src/console/templates/askama.toml"
)]
struct Flags {
    rows: Vec<Flag>,
    account: Option<Uuid>,
    csrf: String,
    next: Option<Uuid>,
    lang: &'static str,
}

#[derive(Deserialize)]
struct FlagQuery {
    account: Option<Uuid>,
    before: Option<Uuid>,
    lang: Option<String>,
}

async fn flags(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(query): Query<FlagQuery>,
) -> Result<Response> {
    let lang = locale::select(query.lang.as_deref(), &headers).ok_or(INVALID)?;
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    let mut rows: Vec<Flag> = sqlx::query_as(
        "SELECT f.id,f.account_id,v.config->>'name' AS rule_name,f.version,f.window_start,
         f.evaluation_id,f.flagged_at,f.cleared_at,f.cleared_reason
         FROM admin_integrity_account_flags f
         JOIN admin_integrity_rule_versions v USING(rule_id,version)
         WHERE ($1::uuid IS NULL OR f.account_id=$1) AND ($2::uuid IS NULL OR f.id<$2)
         ORDER BY f.id DESC LIMIT 201",
    )
    .bind(query.account)
    .bind(query.before)
    .fetch_all(&mut *tx)
    .await
    .map_err(storage)?;
    let next = if rows.len() > 200 {
        rows.pop();
        rows.last().map(|row| row.id)
    } else {
        None
    };
    let view = Flags {
        rows,
        account: query.account,
        next,
        csrf: csrf(&session).await?,
        lang,
    };
    audit(
        &mut tx,
        actor,
        "console.integrity.flags.viewed",
        FLAGS,
        json!({"account":query.account,"before":query.before}),
    )
    .await?;
    tx.commit().await.map_err(storage)?;
    Ok(page(&view))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ClearFlag {
    #[serde(skip_serializing)]
    _csrf: String,
    #[serde(skip_serializing)]
    submission: Uuid,
    reason: String,
}

/// Clearing records who, when and why; it changes nothing outside the flag row.
async fn clear_flag(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Extension(_): Extension<oteryn_web::csrf::Verified>,
    Path(id): Path<Uuid>,
    Query(query): Query<locale::LocaleQuery>,
    Form(form): Form<ClearFlag>,
) -> Result<Response> {
    let mut tx = state.transaction(actor, MANAGE, &[]).await?;
    let route = format!("{FLAGS}/{id}");
    let location = format!("{FLAGS}{}", locale_suffix(query.lang.as_deref())?);
    if let Some(response) = replay(&mut tx, actor, form.submission, &route, &form).await? {
        return Ok(response);
    }
    let normalized = oteryn_web::normalize_textarea(&form.reason);
    let reason = bounded(&normalized)?;
    let (account, cleared): (Uuid, bool) = sqlx::query_as(
        "SELECT account_id,cleared_at IS NOT NULL FROM admin_integrity_account_flags
         WHERE id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(storage)?
    .ok_or(MISSING)?;
    if cleared {
        return Err(CONFLICT);
    }
    sqlx::query(
        "UPDATE admin_integrity_account_flags
         SET cleared_at=clock_timestamp(),cleared_by=$2,cleared_reason=$3 WHERE id=$1",
    )
    .bind(id)
    .bind(actor.account)
    .bind(reason)
    .execute(&mut *tx)
    .await
    .map_err(storage)?;
    audit(
        &mut tx,
        actor,
        "console.integrity.flag.cleared",
        &format!("account:{account}"),
        json!({"flag_id":id,"reason":reason}),
    )
    .await?;
    finish_mutation(tx, actor, form.submission, &route, &form, &location).await
}

#[derive(sqlx::FromRow)]
struct Login {
    created_at: OffsetDateTime,
    ip: Option<String>,
    device: Option<String>,
}

#[derive(Template)]
#[template(
    path = "admin/integrity_sensitive.html",
    config = "src/console/templates/askama.toml"
)]
struct Sensitive {
    account: Uuid,
    case_id: Option<Uuid>,
    rows: Vec<Login>,
    lang: &'static str,
}

const LOGIN_HISTORY: &str = "SELECT created_at,
    CASE WHEN $2 THEN host(ip) WHEN ip IS NOT NULL THEN '' END AS ip,
    CASE WHEN $2 THEN nullif(device,'') WHEN device<>'' THEN '' END AS device
    FROM security_events WHERE account_id=$1 AND kind='login_succeeded'
    ORDER BY created_at DESC,id DESC LIMIT 200";

impl Sensitive {
    fn display(&self, value: Option<&str>) -> String {
        match (value, self.case_id) {
            (None, _) => super::text(self.lang, "unavailable"),
            (Some(_), None) => super::text(self.lang, "integrity-login-masked"),
            (Some(value), Some(_)) => value.to_owned(),
        }
    }
}

async fn sensitive(
    state: Integrity,
    Extension(actor): Extension<CheckContext>,
    Path(account): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<locale::LocaleQuery>,
) -> Result<Response> {
    let lang = locale::select(query.lang.as_deref(), &headers).ok_or(INVALID)?;
    let mut tx = state.transaction(actor, SENSITIVE, &[]).await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1)")
        .bind(account)
        .fetch_one(&mut *tx)
        .await
        .map_err(storage)?;
    if !exists {
        return Err(MISSING);
    }
    let subject = format!("account:{account}");
    let case_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM admin_integrity_cases
        WHERE subject=$1 AND closed_at IS NULL ORDER BY opened_at DESC,id DESC LIMIT 1 FOR SHARE",
    )
    .bind(&subject)
    .fetch_optional(&mut *tx)
    .await
    .map_err(storage)?;
    let rows = sqlx::query_as(LOGIN_HISTORY)
        .bind(account)
        .bind(case_id.is_some())
        .fetch_all(&mut *tx)
        .await
        .map_err(storage)?;
    audit(
        &mut tx,
        actor,
        "console.integrity.sensitive.viewed",
        &subject,
        json!({"case_id":case_id,"unmasked":case_id.is_some()}),
    )
    .await?;
    tx.commit().await.map_err(storage)?;
    Ok(page(&Sensitive {
        account,
        case_id,
        rows,
        lang,
    }))
}

#[cfg(test)]
#[path = "integrity_tests.rs"]
mod tests;
