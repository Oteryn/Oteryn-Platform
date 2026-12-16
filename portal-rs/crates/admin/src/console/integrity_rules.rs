//! Platform-local integrity rules and alerts. The evaluator has no command channel.
use super::*;
use axum::extract::{DefaultBodyLimit, Path};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use time::OffsetDateTime;

#[path = "integrity/evaluator.rs"]
mod evaluator;
pub use evaluator::IntegrityEvaluation;

const ALERTS: &str = "/console/integrity/alerts";
pub(super) const RULES: &str = "/console/integrity/rules";
const READ: Permission = Permission::GameAnalyticsPlayer;
const WRITE: Permission = Permission::ManageRoles;
type Tx<'a> = Transaction<'a, Postgres>;
type Http<T> = Result<T, StatusCode>;

#[derive(Clone)]
struct Integrity {
    pool: PgPool,
    enabled: bool,
    /// Account flags from active rules (`OTERYN_ADMIN_INTEGRITY_FLAGS`).
    flags: bool,
}

pub(super) fn routes(pool: PgPool, enabled: bool) -> Router {
    router(Integrity {
        pool,
        enabled: enabled && control_enabled(),
        flags: super::integrity::account_flags_enabled(),
    })
}

fn router(state: Integrity) -> Router {
    if !state.enabled {
        return Router::new();
    }
    Router::new()
        .route(RULES, get(rules).post(create))
        .route("/console/integrity/rules/{id}", get(history).post(edit))
        .route(
            "/console/integrity/rules/{id}/{action}",
            axum::routing::post(lifecycle),
        )
        .route(ALERTS, get(alerts))
        .route("/console/integrity/alerts/{id}", axum::routing::post(ack))
        .layer(DefaultBodyLimit::max(8 * 1024))
        .with_state(state)
}

#[cfg(test)]
pub(super) fn enabled_test_router(pool: PgPool) -> Router {
    router(Integrity {
        pool,
        enabled: true,
        flags: false,
    })
}

fn control_enabled() -> bool {
    crate::control::Config::from_env().enabled
}

fn authorizer(pool: &PgPool) -> rbac::Authorizer<web::PortalIdentity> {
    rbac::Authorizer::new(pool.clone(), web::PortalIdentity::configured(pool.clone()))
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        })
}

pub(super) async fn visible(pool: &PgPool, context: CheckContext) -> bool {
    control_enabled() && authorizer(pool).check(context, READ).await.is_ok()
}

fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

fn denied(error: rbac::Error) -> StatusCode {
    match error {
        rbac::Error::Denied => StatusCode::FORBIDDEN,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

impl Integrity {
    async fn begin(&self, context: CheckContext, write: bool) -> Http<Tx<'_>> {
        if !self.enabled {
            return Err(StatusCode::NOT_FOUND);
        }
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        let auth = authorizer(&self.pool);
        if write {
            rbac::mutation_budget(&mut tx).await.map_err(unavailable)?;
            rbac::authorize_mutation(
                &mut tx,
                &[],
                &auth,
                context,
                &[Permission::Access, READ, WRITE],
            )
            .await
            .map_err(denied)?;
        } else {
            rbac::mutation_budget(&mut tx).await.map_err(unavailable)?;
            // Take the account lock before check_in locks the actor's session and MFA rows.
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
                .bind(context.account)
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?;
            auth.check_in(&mut tx, context, READ)
                .await
                .map_err(denied)?;
        }
        Ok(tx)
    }
}

pub(super) async fn authorize_case_alert(
    pool: &PgPool,
    tx: &mut Tx<'_>,
    actor: CheckContext,
    id: Uuid,
) -> Http<()> {
    authorizer(pool)
        .check_in(tx, actor, READ)
        .await
        .map_err(denied)?;
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM admin_integrity_evaluations
         WHERE id=$1 AND mode='active' AND status='hit')",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if !active {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(())
}

pub(super) async fn audit(
    tx: &mut Tx<'_>,
    context: CheckContext,
    action: &str,
    target: &str,
    before: Value,
    after: Value,
) -> Http<()> {
    crate::audit::append(
        tx,
        crate::audit::Entry {
            context: crate::audit::AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            action,
            target,
            before,
            after,
        },
    )
    .await
    .map_err(denied)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    ItemSupply,
    MarketPrice,
    Wealth,
    LoginVolume,
    /// Successful Platform logins per account; the only kind that names accounts.
    AccountLogins,
}

impl Kind {
    fn id(self) -> &'static str {
        match self {
            Self::ItemSupply => "item_supply",
            Self::MarketPrice => "market_price",
            Self::Wealth => "wealth",
            Self::LoginVolume => "login_volume",
            Self::AccountLogins => "account_logins",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::ItemSupply => "integrity-item-supply",
            Self::MarketPrice => "integrity-market-price",
            Self::Wealth => "integrity-wealth",
            Self::LoginVolume => "integrity-login-volume",
            Self::AccountLogins => "integrity-account-logins",
        }
    }

    /// Platform-login kinds have no world scope.
    fn platform(self) -> bool {
        matches!(self, Self::LoginVolume | Self::AccountLogins)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct Config {
    name: String,
    kind: Kind,
    threshold: f64,
    window_days: i32,
    world: String,
    vocation: String,
    min_level: String,
    max_level: String,
}

const KINDS: [Kind; 4] = [
    Kind::ItemSupply,
    Kind::MarketPrice,
    Kind::Wealth,
    Kind::LoginVolume,
];

/// The account kind is offered only while account flags are on.
fn kinds(flags: bool) -> Vec<Kind> {
    let mut kinds = KINDS.to_vec();
    if flags {
        kinds.push(Kind::AccountLogins);
    }
    kinds
}

impl Config {
    fn supported_scope(&self) -> bool {
        self.vocation.is_empty()
            && self.min_level.is_empty()
            && self.max_level.is_empty()
            && (!self.kind.platform() || self.world.is_empty())
            && (self.kind != Kind::MarketPrice || self.window_days >= 2)
    }

    fn validate(&self, shadow_days: i32) -> Http<()> {
        fn label(value: &str, limit: usize) -> bool {
            value.len() <= limit && value.trim() == value && !value.chars().any(char::is_control)
        }
        if !label(&self.name, 128)
            || self.name.is_empty()
            || !label(&self.world, 256)
            || !self.supported_scope()
            || !self.threshold.is_finite()
            || self.threshold <= 0.0
            || !(1..=14).contains(&self.window_days)
            || !(7..=14).contains(&shadow_days)
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    _csrf: String,
    create_id: Option<Uuid>,
    version: Option<i32>,
    name: String,
    kind: Kind,
    threshold: f64,
    window_days: i32,
    world: String,
    #[serde(default)]
    vocation: String,
    #[serde(default)]
    min_level: String,
    #[serde(default)]
    max_level: String,
    shadow_days: i32,
}

impl Edit {
    fn config(self) -> Http<(Config, i32)> {
        let config = Config {
            name: self.name,
            kind: self.kind,
            threshold: self.threshold,
            window_days: self.window_days,
            world: self.world,
            vocation: self.vocation,
            min_level: self.min_level,
            max_level: self.max_level,
        };
        config.validate(self.shadow_days)?;
        Ok((config, self.shadow_days))
    }
}

#[derive(sqlx::FromRow, Serialize)]
struct Rule {
    rule_id: Uuid,
    version: i32,
    config: sqlx::types::Json<Config>,
    shadow_days: i32,
    created_at: OffsetDateTime,
    promoted_at: Option<OffsetDateTime>,
    archived_at: Option<OffsetDateTime>,
}

impl Rule {
    fn status(&self) -> &'static str {
        if self.archived_at.is_some() {
            "integrity-archived"
        } else if self.promoted_at.is_some() {
            "integrity-active"
        } else {
            "integrity-shadow"
        }
    }

    fn editable(&self) -> bool {
        self.archived_at.is_none()
    }

    fn shadow_until(&self) -> OffsetDateTime {
        self.created_at + time::Duration::days(i64::from(self.shadow_days))
    }

    fn promotable(&self, now: OffsetDateTime) -> bool {
        self.editable() && self.promoted_at.is_none() && now >= self.shadow_until()
    }
}

#[derive(Template)]
#[template(
    path = "admin/integrity_rules.html",
    config = "src/console/templates/askama.toml"
)]
struct Rules {
    lang: &'static str,
    rules: Vec<Rule>,
    history: bool,
    create_id: Uuid,
    can_write: bool,
    csrf: String,
    kinds: Vec<Kind>,
    flags: bool,
    now: OffsetDateTime,
}

impl Rules {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

async fn rules(
    State(state): State<Integrity>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
) -> Http<Response> {
    render_rules(
        state,
        context,
        session,
        lang(&headers, None, &selection),
        None,
    )
    .await
}

async fn history(
    State(state): State<Integrity>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
) -> Http<Response> {
    render_rules(
        state,
        context,
        session,
        lang(&headers, None, &selection),
        Some(id),
    )
    .await
}

async fn render_rules(
    state: Integrity,
    context: CheckContext,
    session: BrowserSession,
    lang: &'static str,
    id: Option<Uuid>,
) -> Http<Response> {
    let mut tx = state.begin(context, false).await?;
    let rules: Vec<Rule> = sqlx::query_as(
        "SELECT v.*, r.archived_at FROM admin_integrity_rules r
         JOIN admin_integrity_rule_versions v ON v.rule_id=r.id
         WHERE ($1::uuid IS NOT NULL AND r.id=$1)
            OR ($1 IS NULL AND v.version=(SELECT max(version) FROM admin_integrity_rule_versions WHERE rule_id=r.id))
         ORDER BY r.id DESC, v.version DESC")
        .bind(id).fetch_all(&mut *tx).await.map_err(unavailable)?;
    if id.is_some() && rules.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    let can_write = authorizer(&state.pool)
        .check_in(&mut tx, context, WRITE)
        .await
        .is_ok();
    audit(
        &mut tx,
        context,
        "console.integrity.rules_viewed",
        &id.map_or_else(|| "integrity-rules".into(), |id| id.to_string()),
        Value::Null,
        Value::Null,
    )
    .await?;
    tx.commit().await.map_err(unavailable)?;
    Ok(oteryn_web::render(&Rules {
        lang,
        rules,
        history: id.is_some(),
        create_id: Uuid::now_v7(),
        can_write,
        kinds: kinds(state.flags),
        flags: state.flags,
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        now: OffsetDateTime::now_utc(),
    }))
}

async fn insert_version(
    tx: &mut Tx<'_>,
    id: Uuid,
    version: i32,
    config: &Config,
    days: i32,
) -> Http<()> {
    sqlx::query("INSERT INTO admin_integrity_rule_versions(rule_id,version,config,shadow_days) VALUES($1,$2,$3,$4)")
        .bind(id).bind(version).bind(sqlx::types::Json(config)).bind(days)
        .execute(&mut **tx).await.map_err(unavailable)?;
    Ok(())
}

fn redirect(language: &str, alerts: bool) -> Response {
    let path = if alerts { ALERTS } else { RULES };
    Redirect::to(&format!("{path}?lang={language}")).into_response()
}

async fn create(
    State(state): State<Integrity>,
    Extension(context): Extension<CheckContext>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
    Form(form): Form<Edit>,
) -> Http<Response> {
    let mut tx = state.begin(context, true).await?;
    if form.version.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let id = form
        .create_id
        .filter(|id| id.get_version_num() == 7)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let (config, days) = form.config()?;
    if !kinds(state.flags).contains(&config.kind) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let inserted =
        sqlx::query("INSERT INTO admin_integrity_rules(id) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?
            .rows_affected()
            == 1;
    if !inserted {
        let replay: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM admin_integrity_rule_versions v
             JOIN audit_log a ON a.target=$1::uuid::text
             WHERE v.rule_id=$1 AND v.version=1 AND v.config=$2 AND v.shadow_days=$3
               AND a.actor=$4 AND a.action='console.integrity.rule_created')",
        )
        .bind(id)
        .bind(sqlx::types::Json(&config))
        .bind(days)
        .bind(context.account)
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        if !replay {
            return Err(StatusCode::CONFLICT);
        }
        tx.commit().await.map_err(unavailable)?;
        return Ok(redirect(lang(&headers, None, &selection), false));
    }
    insert_version(&mut tx, id, 1, &config, days).await?;
    audit(
        &mut tx,
        context,
        "console.integrity.rule_created",
        &id.to_string(),
        Value::Null,
        json!({"version":1,"config":config,"shadow_days":days}),
    )
    .await?;
    tx.commit().await.map_err(unavailable)?;
    Ok(redirect(lang(&headers, None, &selection), false))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Lifecycle {
    Promote,
    /// Back to shadow mode; offered only while account flags are on.
    Demote,
    Archive,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Version {
    version: i32,
    _csrf: String,
}

async fn lock_rule(tx: &mut Tx<'_>, id: Uuid) -> Result<Option<Rule>, sqlx::Error> {
    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM admin_integrity_rules WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
    if exists.is_none() {
        return Ok(None);
    }
    sqlx::query_as("SELECT v.*, r.archived_at FROM admin_integrity_rule_versions v
        JOIN admin_integrity_rules r ON r.id=v.rule_id WHERE v.rule_id=$1 ORDER BY version DESC LIMIT 1")
        .bind(id).fetch_optional(&mut **tx).await
}

async fn current_version(tx: &mut Tx<'_>, id: Uuid, expected: i32) -> Http<Rule> {
    let current = lock_rule(tx, id)
        .await
        .map_err(unavailable)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if !current.editable() || current.version != expected {
        return Err(StatusCode::CONFLICT);
    }
    Ok(current)
}

async fn edit(
    State(state): State<Integrity>,
    Extension(context): Extension<CheckContext>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
    Form(form): Form<Edit>,
) -> Http<Response> {
    let mut tx = state.begin(context, true).await?;
    if form.create_id.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let expected = form.version.ok_or(StatusCode::BAD_REQUEST)?;
    let (config, days) = form.config()?;
    if !kinds(state.flags).contains(&config.kind) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let current = current_version(&mut tx, id, expected).await?;
    if current.config.0 == config && current.shadow_days == days {
        return Err(StatusCode::CONFLICT);
    }
    let version = expected.checked_add(1).ok_or(StatusCode::CONFLICT)?;
    insert_version(&mut tx, id, version, &config, days).await?;
    audit(
        &mut tx,
        context,
        "console.integrity.rule_edited",
        &id.to_string(),
        json!(current),
        json!({"version":version,"config":config,"shadow_days":days}),
    )
    .await?;
    tx.commit().await.map_err(unavailable)?;
    Ok(redirect(lang(&headers, None, &selection), false))
}

async fn lifecycle(
    State(state): State<Integrity>,
    Extension(context): Extension<CheckContext>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    Path((id, action)): Path<(Uuid, Lifecycle)>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
    Form(form): Form<Version>,
) -> Http<Response> {
    if matches!(action, Lifecycle::Demote) && !state.flags {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut tx = state.begin(context, true).await?;
    let current = current_version(&mut tx, id, form.version).await?;
    let (action, after) = match action {
        Lifecycle::Promote => {
            let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
            if !current.promotable(now) {
                return Err(StatusCode::CONFLICT);
            }
            sqlx::query("UPDATE admin_integrity_rule_versions SET promoted_at=$3 WHERE rule_id=$1 AND version=$2")
                .bind(id).bind(form.version).bind(now).execute(&mut *tx).await.map_err(unavailable)?;
            (
                "console.integrity.rule_promoted",
                json!({"version":form.version,"promoted_at":now}),
            )
        }
        Lifecycle::Demote => {
            if current.promoted_at.is_none() {
                return Err(StatusCode::CONFLICT);
            }
            sqlx::query("UPDATE admin_integrity_rule_versions SET promoted_at=NULL WHERE rule_id=$1 AND version=$2")
                .bind(id).bind(form.version).execute(&mut *tx).await.map_err(unavailable)?;
            (
                "console.integrity.rule_demoted",
                json!({"version":form.version,"promoted_at":null}),
            )
        }
        Lifecycle::Archive => {
            let at: OffsetDateTime = sqlx::query_scalar("UPDATE admin_integrity_rules SET archived_at=clock_timestamp() WHERE id=$1 RETURNING archived_at")
                .bind(id).fetch_one(&mut *tx).await.map_err(unavailable)?;
            (
                "console.integrity.rule_archived",
                json!({"version":form.version,"archived_at":at}),
            )
        }
    };
    audit(
        &mut tx,
        context,
        action,
        &id.to_string(),
        json!(current),
        after,
    )
    .await?;
    tx.commit().await.map_err(unavailable)?;
    Ok(redirect(lang(&headers, None, &selection), false))
}

#[derive(sqlx::FromRow)]
struct Evaluation {
    id: Uuid,
    name: String,
    version: i32,
    window_start: OffsetDateTime,
    mode: String,
    status: String,
    hit_count: i32,
    acknowledged_at: Option<OffsetDateTime>,
    evaluated_at: OffsetDateTime,
}

impl Evaluation {
    fn is_alert(&self) -> bool {
        self.mode == "active" && self.status == "hit"
    }

    fn status_label(&self) -> &'static str {
        match self.status.as_str() {
            "hit" => "integrity-hit",
            "clear" => "integrity-clear",
            _ => "integrity-no-data",
        }
    }
}

#[derive(Template)]
#[template(
    path = "admin/integrity_alerts.html",
    config = "src/console/templates/askama.toml"
)]
struct Alerts {
    lang: &'static str,
    alerts: Vec<Evaluation>,
    shadow: Vec<Evaluation>,
    observations: Vec<Evaluation>,
    can_write: bool,
    can_open_case: bool,
    csrf: String,
}

impl Alerts {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

#[cfg(test)]
pub(super) fn render_test_alert(id: Uuid, csrf: &str) -> Result<String, askama::Error> {
    Alerts {
        lang: "en",
        alerts: vec![Evaluation {
            id,
            name: "Test rule".into(),
            version: 1,
            window_start: OffsetDateTime::UNIX_EPOCH,
            mode: "active".into(),
            status: "hit".into(),
            hit_count: 1,
            acknowledged_at: None,
            evaluated_at: OffsetDateTime::UNIX_EPOCH,
        }],
        shadow: vec![],
        observations: vec![],
        can_write: false,
        can_open_case: true,
        csrf: csrf.into(),
    }
    .render()
}

async fn alerts(
    State(state): State<Integrity>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
) -> Http<Response> {
    let mut tx = state.begin(context, false).await?;
    let rows: Vec<Evaluation> = sqlx::query_as(
        "SELECT id, config->>'name' AS name, e.version, window_start, mode, status, hit_count, acknowledged_at, evaluated_at
         FROM (VALUES ('active',true), ('active',false), ('shadow',true), ('shadow',false)) bucket(mode_key,hit)
         CROSS JOIN LATERAL (
             SELECT * FROM admin_integrity_evaluations
             WHERE mode=bucket.mode_key AND (status='hit')=bucket.hit
             ORDER BY acknowledged_at NULLS FIRST, window_start DESC, id DESC LIMIT 100
         ) e
         JOIN admin_integrity_rule_versions v USING(rule_id, version)
         ORDER BY acknowledged_at NULLS FIRST, window_start DESC, id DESC")
        .fetch_all(&mut *tx).await.map_err(unavailable)?;
    let mut alerts = Vec::new();
    let mut shadow = Vec::new();
    let mut observations = Vec::new();
    for row in rows {
        if row.mode == "shadow" {
            shadow.push(row);
        } else if row.is_alert() {
            alerts.push(row);
        } else {
            observations.push(row);
        }
    }
    let can_write = authorizer(&state.pool)
        .check_in(&mut tx, context, WRITE)
        .await
        .is_ok();
    let can_open_case = authorizer(&state.pool)
        .check_in(&mut tx, context, super::integrity::MANAGE)
        .await
        .is_ok();
    audit(
        &mut tx,
        context,
        "console.integrity.alerts_viewed",
        "integrity-alerts",
        Value::Null,
        Value::Null,
    )
    .await?;
    tx.commit().await.map_err(unavailable)?;
    Ok(oteryn_web::render(&Alerts {
        lang: lang(&headers, None, &selection),
        alerts,
        shadow,
        observations,
        can_write,
        can_open_case,
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ack {
    _csrf: String,
}

async fn ack(
    State(state): State<Integrity>,
    Extension(context): Extension<CheckContext>,
    Extension(_csrf): Extension<oteryn_web::csrf::Verified>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Query(selection): Query<Selection>,
    Form(_form): Form<Ack>,
) -> Http<Response> {
    let mut tx = state.begin(context, true).await?;
    let at: Option<OffsetDateTime> = sqlx::query_scalar(
        "UPDATE admin_integrity_evaluations SET acknowledged_at=clock_timestamp()
         WHERE id=$1 AND mode='active' AND status='hit' AND acknowledged_at IS NULL RETURNING acknowledged_at")
        .bind(id).fetch_optional(&mut *tx).await.map_err(unavailable)?;
    let at = at.ok_or(StatusCode::CONFLICT)?;
    audit(
        &mut tx,
        context,
        "console.integrity.alert_acknowledged",
        &id.to_string(),
        Value::Null,
        json!({"acknowledged_at":at}),
    )
    .await?;
    tx.commit().await.map_err(unavailable)?;
    Ok(redirect(lang(&headers, None, &selection), true))
}

#[cfg(test)]
#[path = "integrity/tests.rs"]
mod tests;
