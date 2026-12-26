//! Platform producer of the Game enforcement command wire
//! (`oteryn-v2-game-enforcement-wire-v1`, contract Part A): the T34 command
//! journal (outbox) and the four Game-initiated `/internal/v1` routes.
//!
//! Mount only behind the verified TLS 1.3 / HTTP/1.1 internal listener. Every
//! response carries `Cache-Control: no-store, private`; non-200 bodies are empty.
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use oteryn_admin::support::{
    CharacterEnforcement, EnforcementOutcome, EnforcementProfile, EnforcementResultState,
    Error as StaffError, StoredEnforcementResult,
};
use oteryn_internal_api::{
    canonical::{self, Shape, Value},
    guard::{self, IdentityMap, JsonRule, RoutePolicy, VerifiedClient},
};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tower::ServiceExt;
use uuid::Uuid;

#[path = "enforcement_restore.rs"]
mod restore;
pub(crate) use restore::lock_restore;
pub use restore::{
    lock_expiry_publication, outstanding_count_in_tx, outstanding_in, reopen_in, reopen_in_tx,
};

pub const STREAM_PATH: &str = "/internal/v1/support/enforcement-commands/stream/read";
pub const COMMAND_PATH: &str = "/internal/v1/support/enforcement-commands/commands/read";
pub const RESULTS_PATH: &str = "/internal/v1/support/enforcement-commands/results";
pub const RECONCILE_PATH: &str = "/internal/v1/support/enforcement-commands/reconcile/read";
/// Reader group: A1, A2 and A4.
pub const READER_GROUP: &str = "support-enforcement-reader";
/// Results group: A3.
pub const RESULTS_GROUP: &str = "support-enforcement-results";
pub const READER_IDENTITY: &str = "PORTAL_GAME_ENFORCEMENT_READER_IDENTITY";
pub const RESULTS_IDENTITY: &str = "PORTAL_GAME_ENFORCEMENT_RESULTS_IDENTITY";
const MAX_PAGE: usize = 262144;
const MAX_COMMAND: usize = 1024;
const MAX_RESULT: usize = 1024;

static COMMAND_SHAPE: Shape = Shape::Object(&[
    ("operation_id", Shape::Scalar),
    ("sanction_stream_id", Shape::Scalar),
    ("command_version", Shape::Scalar),
    ("intent", Shape::Scalar),
    ("profile", Shape::Scalar),
    ("decision_revision", Shape::Scalar),
    ("prior_decision_revision", Shape::Scalar),
    ("policy_revision", Shape::Scalar),
    ("account_id", Shape::Scalar),
    ("character_id", Shape::Scalar),
    ("effective_at_ms", Shape::Scalar),
    ("expires_at_ms", Shape::Scalar),
    ("reason_code", Shape::Scalar),
    ("decided_at_ms", Shape::Scalar),
    ("audit_ref", Shape::Scalar),
    ("correlation_id", Shape::Scalar),
]);
static RESULT_SHAPE: Shape = Shape::Object(&[
    ("schema", Shape::Scalar),
    ("operation_id", Shape::Scalar),
    ("sanction_stream_id", Shape::Scalar),
    ("command_digest", Shape::Scalar),
    ("receipt_revision", Shape::Scalar),
    ("state", Shape::Scalar),
    ("result_code", Shape::Scalar),
    ("accepted_decision_revision", Shape::Scalar),
    ("stream_state", Shape::Scalar),
    ("effective_until_ms", Shape::Scalar),
    ("runtime_effect", Shape::Scalar),
    ("capability_revision", Shape::Scalar),
    ("recovery_generation", Shape::Scalar),
    ("decided_at_ms", Shape::Scalar),
]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Mute,
    Jail,
}
impl Profile {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "MUTE" => Some(Self::Mute),
            "JAIL" => Some(Self::Jail),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mute => "MUTE",
            Self::Jail => "JAIL",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Apply,
    Replace,
    Revoke,
    Expire,
}
impl Intent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "APPLY",
            Self::Replace => "REPLACE",
            Self::Revoke => "REVOKE",
            Self::Expire => "EXPIRE",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        match value {
            "APPLY" => Some(Self::Apply),
            "REPLACE" => Some(Self::Replace),
            "REVOKE" => Some(Self::Revoke),
            "EXPIRE" => Some(Self::Expire),
            _ => None,
        }
    }
}

/// `PORTAL_GAME_ENFORCEMENT_PROFILES`: a profile not listed produces no command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Profiles {
    mute: bool,
    jail: bool,
}
impl Profiles {
    /// Unset is `[]`. Anything but a JSON list of distinct `MUTE` / `JAIL` is refused.
    pub fn parse(raw: Option<&str>) -> Result<Self, Error> {
        let Some(raw) = raw else {
            return Ok(Self::default());
        };
        let names: Vec<String> = serde_json::from_str(raw).map_err(|_| Error::Invalid)?;
        let mut profiles = Self::default();
        for name in names {
            let slot = match name.as_str() {
                "MUTE" => &mut profiles.mute,
                "JAIL" => &mut profiles.jail,
                _ => return Err(Error::Invalid),
            };
            if *slot {
                return Err(Error::Invalid);
            }
            *slot = true;
        }
        Ok(profiles)
    }
    pub(crate) fn intersection(self, other: Self) -> Self {
        Self {
            mute: self.mute && other.mute,
            jail: self.jail && other.jail,
        }
    }

    pub fn enabled(&self, profile: Profile) -> bool {
        match profile {
            Profile::Mute => self.mute,
            Profile::Jail => self.jail,
        }
    }
}

/// Contract §6.6. Both groups default off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub reader_enabled: bool,
    pub results_enabled: bool,
    pub profiles: Profiles,
    pub requests_per_minute: u32,
}
impl Settings {
    pub(super) fn allows_profile(self, profile: Profile) -> bool {
        self.reader_enabled && self.results_enabled && self.profiles.enabled(profile)
    }
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            reader_enabled: false,
            results_enabled: false,
            profiles: Profiles::default(),
            requests_per_minute: 1200,
        }
    }
}
impl Settings {
    /// An unknown profile or an out-of-range budget disables the whole surface.
    pub fn from_lookup(mut get: impl FnMut(&str) -> Option<String>) -> Self {
        let flag = get("PORTAL_GAME_ENFORCEMENT_ENABLED").as_deref() == Some("true");
        let profiles = Profiles::parse(get("PORTAL_GAME_ENFORCEMENT_PROFILES").as_deref());
        let budget = match get("PORTAL_GAME_ENFORCEMENT_REQUESTS_PER_MINUTE") {
            None => Some(1200),
            Some(raw) => raw
                .parse::<u32>()
                .ok()
                .filter(|n| (1..=6000).contains(n) && raw == n.to_string()),
        };
        let enabled = flag && profiles.is_ok() && budget.is_some();
        Self {
            reader_enabled: enabled,
            results_enabled: enabled,
            profiles: profiles.unwrap_or_default(),
            requests_per_minute: budget.unwrap_or(1200),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid enforcement wire input")]
    Invalid,
    #[error("enforcement operation not found")]
    NotFound,
    #[error("enforcement revision or fencing conflict")]
    Conflict,
    #[error("enforcement decision revision is stale")]
    Stale,
    #[error("enforcement encoding unavailable")]
    Encoding,
    #[error("enforcement storage unavailable")]
    Storage(#[from] sqlx::Error),
}

/// One command (§3.2). Built server-side from an authorized Platform decision;
/// browser input never supplies its identities or revisions (§6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub operation_id: Uuid,
    pub sanction_stream_id: Uuid,
    pub intent: Intent,
    pub profile: Profile,
    pub decision_revision: i64,
    pub prior_decision_revision: Option<i64>,
    pub policy_revision: i64,
    pub account_id: Uuid,
    pub character_id: Uuid,
    pub effective_at_ms: Option<i64>,
    pub expires_at_ms: Option<i64>,
    pub reason_code: Option<u16>,
    pub decided_at_ms: i64,
    pub audit_ref: Uuid,
    pub correlation_id: Uuid,
}
impl Command {
    fn validate(&self) -> Result<(), Error> {
        for id in [
            self.operation_id,
            self.sanction_stream_id,
            self.account_id,
            self.character_id,
            self.audit_ref,
            self.correlation_id,
        ] {
            super::valid_id(id).map_err(|_| Error::Invalid)?;
        }
        let positive = |n: i64| n >= 1;
        if !positive(self.decision_revision)
            || !positive(self.policy_revision)
            || !positive(self.decided_at_ms)
            || self.reason_code == Some(0)
        {
            return Err(Error::Invalid);
        }
        let timed = matches!(
            (self.effective_at_ms, self.expires_at_ms),
            (Some(start), Some(end)) if start >= 1 && end > start
        );
        let untimed = self.effective_at_ms.is_none() && self.expires_at_ms.is_none();
        let newer = self
            .prior_decision_revision
            .is_some_and(|prior| prior >= 1 && self.decision_revision > prior);
        let valid = match self.intent {
            Intent::Apply => {
                self.prior_decision_revision.is_none() && timed && self.reason_code.is_some()
            }
            Intent::Replace => newer && timed && self.reason_code.is_some(),
            Intent::Revoke => newer && untimed && self.reason_code.is_some(),
            Intent::Expire => {
                self.prior_decision_revision.is_none() && untimed && self.reason_code.is_none()
            }
        };
        if valid { Ok(()) } else { Err(Error::Invalid) }
    }

    /// The exact canonical bytes A1 and A2 serve.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        let optional = |n: Option<i64>| n.map_or(Value::Null, Value::Signed);
        let value = object(vec![
            ("operation_id", text(self.operation_id)),
            ("sanction_stream_id", text(self.sanction_stream_id)),
            ("command_version", Value::Signed(1)),
            ("intent", text(self.intent.as_str())),
            ("profile", text(self.profile.as_str())),
            ("decision_revision", Value::Signed(self.decision_revision)),
            (
                "prior_decision_revision",
                optional(self.prior_decision_revision),
            ),
            ("policy_revision", Value::Signed(self.policy_revision)),
            ("account_id", text(self.account_id)),
            ("character_id", text(self.character_id)),
            ("effective_at_ms", optional(self.effective_at_ms)),
            ("expires_at_ms", optional(self.expires_at_ms)),
            ("reason_code", optional(self.reason_code.map(i64::from))),
            ("decided_at_ms", Value::Signed(self.decided_at_ms)),
            ("audit_ref", text(self.audit_ref)),
            ("correlation_id", text(self.correlation_id)),
        ]);
        canonical::encode_canonical(&value, MAX_COMMAND, 4, &COMMAND_SHAPE)
            .map_err(|_| Error::Encoding)
    }
}

/// Lowercase SHA-256 hex: `command_digest` and `result_digest`.
pub fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub position: i64,
    pub command_digest: String,
}

async fn latest_command(
    tx: &mut Transaction<'_, Postgres>,
    stream: Uuid,
) -> Result<Option<sqlx::postgres::PgRow>, sqlx::Error> {
    sqlx::query("SELECT c.operation_id,c.decision_revision,c.intent,c.profile,c.account_id,c.character_id,
            (convert_from(r.result,'UTF8')::jsonb->>'accepted_decision_revision')::bigint AS refused_high_water
        FROM support_enforcement_commands c
        LEFT JOIN support_enforcement_current_results r
          ON r.operation_id=c.operation_id AND r.terminal AND r.state='REJECTED'
        WHERE c.sanction_stream_id=$1 ORDER BY c.decision_revision DESC,c.position DESC LIMIT 1")
        .bind(stream)
        .fetch_optional(&mut **tx)
        .await
}

fn accepted_correction_revision(row: &sqlx::postgres::PgRow) -> Result<i64, sqlx::Error> {
    Ok(row
        .try_get::<Option<i64>, _>("refused_high_water")?
        .unwrap_or(row.try_get("decision_revision")?))
}

/// Resolve the Game revision while holding the same lock used by receipt ingestion
/// and journal publication. The caller retains the lock through append and commit.
pub(super) async fn staff_correction_revision(
    tx: &mut Transaction<'_, Postgres>,
    stream: Uuid,
) -> Result<Option<i64>, sqlx::Error> {
    lock_publication(tx).await?;
    latest_command(tx, stream)
        .await?
        .as_ref()
        .map(accepted_correction_revision)
        .transpose()
}

/// Append one command to the journal, in the caller's decision transaction
/// (§6.1). The caller has authorized the decision and owns commit/rollback.
///
/// A profile that is not enabled, and a later decision on a stream that never
/// produced a command (decided while its profile was off, E8), are
/// Platform-local only: `Ok(None)`, nothing written. Ordering per stream is
/// fenced under the publication lock: `APPLY` opens a stream; `REPLACE` and
/// `REVOKE` name the stream's current revision as their precondition; `EXPIRE`
/// reconciles the current timed decision.
pub async fn record(
    tx: &mut Transaction<'_, Postgres>,
    profiles: &Profiles,
    command: &Command,
) -> Result<Option<Recorded>, Error> {
    record_after(tx, profiles, command, None).await
}

// A retry names the journal head verified under the publication lock.
async fn record_after(
    tx: &mut Transaction<'_, Postgres>,
    profiles: &Profiles,
    command: &Command,
    refused_expiry: Option<Uuid>,
) -> Result<Option<Recorded>, Error> {
    let bytes = command.encode()?;
    if !profiles.enabled(command.profile) {
        return Ok(None);
    }
    let command_digest = digest(&bytes);
    // The counter row is the publication lock: a larger position never becomes
    // visible before a smaller one commits, and a rollback removes both.
    let position: i64 = sqlx::query_scalar(
        "SELECT position+1 FROM support_enforcement_counter WHERE singleton FOR UPDATE",
    )
    .fetch_one(&mut **tx)
    .await?;
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM support_enforcement_commands WHERE operation_id=$1)",
    )
    .bind(command.operation_id)
    .fetch_one(&mut **tx)
    .await?;
    if taken {
        return Err(Error::Conflict);
    }
    let latest = latest_command(tx, command.sanction_stream_id).await?;
    match latest {
        None if command.intent != Intent::Apply => return Ok(None),
        None => {}
        Some(row) => {
            if command.intent == Intent::Apply
                || row.try_get::<String, _>("profile")? != command.profile.as_str()
                || row.try_get::<Uuid, _>("account_id")? != command.account_id
                || row.try_get::<Uuid, _>("character_id")? != command.character_id
            {
                return Err(Error::Conflict);
            }
            let current: i64 = row.try_get("decision_revision")?;
            let last =
                Intent::parse(&row.try_get::<String, _>("intent")?).ok_or(Error::Encoding)?;
            let fresh = match command.intent {
                Intent::Apply => false,
                Intent::Replace | Intent::Revoke => {
                    // A rejected request may leave Game on the previous decision.
                    // The next operation advances the journal but fences on Game's receipt.
                    let high_water = accepted_correction_revision(&row)?;
                    command.decision_revision > current
                        && command.prior_decision_revision == Some(high_water)
                }
                Intent::Expire => {
                    command.decision_revision == current
                        && (matches!(last, Intent::Apply | Intent::Replace)
                            || (last == Intent::Expire
                                && refused_expiry == Some(row.try_get("operation_id")?)))
                }
            };
            if !fresh {
                return Err(Error::Stale);
            }
        }
    }
    sqlx::query("UPDATE support_enforcement_counter SET position=$1 WHERE singleton")
        .bind(position)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO support_enforcement_commands(position,operation_id,sanction_stream_id,decision_revision,intent,profile,account_id,character_id,command,command_digest) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
        .bind(position)
        .bind(command.operation_id)
        .bind(command.sanction_stream_id)
        .bind(command.decision_revision)
        .bind(command.intent.as_str())
        .bind(command.profile.as_str())
        .bind(command.account_id)
        .bind(command.character_id)
        .bind(&bytes)
        .bind(&command_digest)
        .execute(&mut **tx)
        .await?;
    Ok(Some(Recorded {
        position,
        command_digest,
    }))
}

pub(super) fn text(value: impl ToString) -> Value {
    Value::String(value.to_string())
}
pub(super) fn object(fields: Vec<(&str, Value)>) -> Value {
    Value::Object(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
}
pub(super) fn uuid7(value: Option<&Value>) -> Result<Uuid, Error> {
    let Some(Value::String(raw)) = value else {
        return Err(Error::Invalid);
    };
    let id = Uuid::parse_str(raw).map_err(|_| Error::Invalid)?;
    if raw.len() != 36 || id.hyphenated().to_string() != *raw {
        return Err(Error::Invalid);
    }
    super::valid_id(id).map_err(|_| Error::Invalid)?;
    Ok(id)
}
pub(super) fn integer(value: Option<&Value>, min: i64, max: i64) -> Result<i64, Error> {
    let n = match value {
        Some(Value::Signed(n)) => *n,
        Some(Value::Unsigned(n)) => i64::try_from(*n).map_err(|_| Error::Invalid)?,
        _ => return Err(Error::Invalid),
    };
    if (min..=max).contains(&n) {
        Ok(n)
    } else {
        Err(Error::Invalid)
    }
}
pub(super) fn string(value: Option<&Value>) -> Result<&str, Error> {
    match value {
        Some(Value::String(s)) => Ok(s),
        _ => Err(Error::Invalid),
    }
}
pub(super) fn exact(value: &Value, members: &[&str]) -> Result<(), Error> {
    match value {
        Value::Object(fields)
            if fields.len() == members.len()
                && members.iter().all(|m| fields.iter().any(|(k, _)| k == m)) =>
        {
            Ok(())
        }
        _ => Err(Error::Invalid),
    }
}

/// A1 / A4 request (§3.1, §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    pub after: Option<i64>,
    pub limit: i64,
}
impl Page {
    fn decode(value: &Value, schema: &str) -> Result<Self, Error> {
        exact(value, &["schema", "after", "limit"])?;
        if string(value.get("schema"))? != schema {
            return Err(Error::Invalid);
        }
        let after = match value.get("after") {
            Some(Value::Null) => None,
            Some(Value::String(s)) => {
                if !(4..=22).contains(&s.len()) {
                    return Err(Error::Invalid);
                }
                let raw = s.strip_prefix("v1:").ok_or(Error::Invalid)?;
                let n = raw.parse::<i64>().map_err(|_| Error::Invalid)?;
                if n <= 0 || raw != n.to_string() {
                    return Err(Error::Invalid);
                }
                Some(n)
            }
            _ => return Err(Error::Invalid),
        };
        Ok(Self {
            after,
            limit: integer(value.get("limit"), 1, 500)?,
        })
    }
}

/// Page envelope around already-canonical items, within the §1.6 byte budget.
fn encode_page(schema: &str, items: Vec<(i64, Vec<u8>)>) -> Result<Vec<u8>, Error> {
    let mut used = 128_usize;
    let mut body = Vec::new();
    let mut after = None;
    for (position, item) in items {
        if used + item.len() + 1 > MAX_PAGE {
            break;
        }
        used += item.len() + 1;
        if after.is_some() {
            body.push(b',');
        }
        body.extend_from_slice(&item);
        after = Some(position);
    }
    let mut bytes = format!("{{\"schema\":\"{schema}\",\"items\":[").into_bytes();
    bytes.extend_from_slice(&body);
    bytes.extend_from_slice(b"],\"next_cursor\":");
    match after {
        Some(n) => bytes.extend_from_slice(format!("\"v1:{n}\"}}").as_bytes()),
        None => bytes.extend_from_slice(b"null}"),
    }
    if bytes.len() > MAX_PAGE {
        return Err(Error::Encoding);
    }
    Ok(bytes)
}

/// A cursor beyond committed history is `Invalid` (400).
async fn beyond_history(tx: &mut Transaction<'_, Postgres>, page: Page) -> Result<(), Error> {
    let committed: i64 =
        sqlx::query_scalar("SELECT position FROM support_enforcement_counter WHERE singleton")
            .fetch_one(&mut **tx)
            .await?;
    if page.after.is_some_and(|n| n > committed) {
        return Err(Error::Invalid);
    }
    Ok(())
}

/// A1: commands in ascending publication position.
pub async fn read_stream(pool: &PgPool, page: Page) -> Result<Vec<u8>, Error> {
    let mut tx = pool.begin().await?;
    beyond_history(&mut tx, page).await?;
    let rows = sqlx::query("SELECT position,command FROM support_enforcement_commands WHERE position>$1 ORDER BY position LIMIT $2")
        .bind(page.after.unwrap_or(0))
        .bind(page.limit)
        .fetch_all(&mut *tx)
        .await?;
    let items = rows
        .iter()
        .map(|row| Ok((row.try_get("position")?, row.try_get("command")?)))
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    tx.commit().await?;
    encode_page("oteryn.enforcement_command_stream_page.v1", items)
}

/// A2: one command's bytes, verbatim.
pub async fn read_command(pool: &PgPool, operation_id: Uuid) -> Result<Option<Vec<u8>>, Error> {
    Ok(
        sqlx::query_scalar(
            "SELECT command FROM support_enforcement_commands WHERE operation_id=$1",
        )
        .bind(operation_id)
        .fetch_optional(pool)
        .await?,
    )
}

/// A4: Platform's view of every operation, in publication order.
pub async fn read_reconcile(pool: &PgPool, page: Page) -> Result<Vec<u8>, Error> {
    let mut tx = pool.begin().await?;
    beyond_history(&mut tx, page).await?;
    let rows = sqlx::query("SELECT c.position,c.operation_id,c.sanction_stream_id,r.state,r.receipt_revision,r.result_digest FROM support_enforcement_commands c LEFT JOIN LATERAL (SELECT state,receipt_revision,result_digest FROM support_enforcement_current_results WHERE operation_id=c.operation_id ORDER BY receipt_revision DESC LIMIT 1) r ON true WHERE c.position>$1 ORDER BY c.position LIMIT $2")
        .bind(page.after.unwrap_or(0))
        .bind(page.limit)
        .fetch_all(&mut *tx)
        .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let state: Option<String> = row.try_get("state")?;
        let item = object(vec![
            (
                "operation_id",
                text(row.try_get::<Uuid, _>("operation_id")?),
            ),
            (
                "sanction_stream_id",
                text(row.try_get::<Uuid, _>("sanction_stream_id")?),
            ),
            ("state", text(state.as_deref().unwrap_or("PENDING"))),
            (
                "receipt_revision",
                row.try_get::<Option<i32>, _>("receipt_revision")?
                    .map_or(Value::Null, |n| Value::Signed(i64::from(n))),
            ),
            (
                "result_digest",
                row.try_get::<Option<String>, _>("result_digest")?
                    .map_or(Value::Null, text),
            ),
        ]);
        let bytes = canonical::encode(&item).map_err(|_| Error::Encoding)?;
        items.push((row.try_get("position")?, bytes));
    }
    tx.commit().await?;
    encode_page("oteryn.enforcement_reconcile_page.v1", items)
}

/// The members of a decoded A3 body that Platform fences on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub operation_id: Uuid,
    pub sanction_stream_id: Uuid,
    pub command_digest: String,
    pub receipt_revision: i32,
    pub recovery_generation: i64,
    pub state: String,
    pub result_code: String,
    accepted_decision_revision: i64,
    stream_state: String,
}
impl Receipt {
    pub fn terminal(&self) -> bool {
        self.state != "ACCEPTED_PENDING"
    }
    /// Every body-only §4.1 / §4.2 rule. Rules that need the command run in `ingest`.
    pub fn decode(value: &Value) -> Result<Self, Error> {
        RESULT_SHAPE.validate(value).map_err(|_| Error::Invalid)?;
        if string(value.get("schema"))? != "oteryn.enforcement_result.v1" {
            return Err(Error::Invalid);
        }
        let operation_id = uuid7(value.get("operation_id"))?;
        let sanction_stream_id = uuid7(value.get("sanction_stream_id"))?;
        let command_digest = string(value.get("command_digest"))?;
        if command_digest.len() != 64
            || !command_digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::Invalid);
        }
        let receipt_revision = integer(value.get("receipt_revision"), 1, 65535)?;
        let state = string(value.get("state"))?;
        let result_code = string(value.get("result_code"))?;
        let code_allowed = match state {
            "ACCEPTED_PENDING" => matches!(result_code, "PENDING_RUNTIME" | "PENDING_EXPIRY"),
            "APPLIED" | "REPLACED" | "REVOKED" | "EXPIRED" => result_code == "OK",
            "REJECTED" => matches!(
                result_code,
                "UNSUPPORTED"
                    | "TARGET_NOT_APPLICABLE"
                    | "TARGET_MISMATCH"
                    | "STALE_REVISION"
                    | "LIFECYCLE_CONFLICT"
                    | "OPERATION_CONFLICT"
                    | "CAPABILITY_CONFLICT"
                    | "INTERNAL_NON_RETRYABLE"
            ),
            _ => false,
        };
        if !code_allowed {
            return Err(Error::Invalid);
        }
        let accepted_revision = integer(value.get("accepted_decision_revision"), 0, i64::MAX)?;
        let stream_state = string(value.get("stream_state"))?;
        if (accepted_revision == 0) != (stream_state == "NONE") {
            return Err(Error::Invalid);
        }
        let open = match stream_state {
            "PENDING" | "ACTIVE" => true,
            "NONE" | "REVOKED" | "EXPIRED" => false,
            _ => return Err(Error::Invalid),
        };
        match (open, value.get("effective_until_ms")) {
            (true, until) => {
                integer(until, 1, i64::MAX)?;
            }
            (false, Some(Value::Null)) => {}
            _ => return Err(Error::Invalid),
        }
        if !matches!(
            string(value.get("runtime_effect"))?,
            "ONLINE_APPLIED" | "ON_NEXT_ADMISSION" | "NONE"
        ) {
            return Err(Error::Invalid);
        }
        let capability = string(value.get("capability_revision"))?;
        if !(1..=64).contains(&capability.len())
            || !capability.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'_' | b':' | b'-')
            })
        {
            return Err(Error::Invalid);
        }
        let recovery_generation = integer(value.get("recovery_generation"), 1, i64::MAX)?;
        integer(value.get("decided_at_ms"), 1, i64::MAX)?;
        Ok(Self {
            operation_id,
            sanction_stream_id,
            command_digest: command_digest.into(),
            receipt_revision: i32::try_from(receipt_revision).map_err(|_| Error::Invalid)?,
            recovery_generation,
            state: state.into(),
            result_code: result_code.into(),
            accepted_decision_revision: accepted_revision,
            stream_state: stream_state.into(),
        })
    }

    fn confirms_command(&self, decision_revision: i64) -> bool {
        let expected = match self.state.as_str() {
            "APPLIED" | "REPLACED" => "ACTIVE",
            "REVOKED" => "REVOKED",
            "EXPIRED" => "EXPIRED",
            _ => return true,
        };
        self.stream_state == expected && self.accepted_decision_revision == decision_revision
    }

    fn fits(&self, intent: Intent) -> bool {
        match self.state.as_str() {
            "ACCEPTED_PENDING" => self.result_code != "PENDING_EXPIRY" || intent == Intent::Expire,
            "APPLIED" => intent == Intent::Apply,
            "REPLACED" => intent == Intent::Replace,
            "REVOKED" => intent == Intent::Revoke,
            "EXPIRED" => intent == Intent::Expire,
            _ => true,
        }
    }
}

/// A3 (§4.3), in one transaction that takes the shared restore lock before
/// locking the operation's command row. The restore fence precedes exact retry
/// detection, and receipt revisions are compared within the active sequence.
/// `bytes` are the exact canonical body. An identical republication writes
/// nothing; changed bytes under a stored key, a foreign `command_digest`, a
/// result above a stored terminal, or a second terminal are `Conflict`.
pub async fn ingest(pool: &PgPool, receipt: &Receipt, bytes: &[u8]) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    restore::lock_restore(&mut tx, false).await?;
    // Keep receipt-driven timer updates ordered with publication and expiry.
    lock_publication(&mut tx).await?;
    let command = sqlx::query(
        "SELECT sanction_stream_id,intent,command_digest,decision_revision,
            (SELECT max(new_generation) FROM support_enforcement_reopens
             WHERE operation_id=$1) AS result_epoch,
            EXISTS(SELECT 1 FROM character_restore_notices
                   WHERE new_recovery_generation>$2) AS lost_to_restore
         FROM support_enforcement_commands WHERE operation_id=$1 FOR UPDATE",
    )
    .bind(receipt.operation_id)
    .bind(format!("{:020}", receipt.recovery_generation))
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    if command.try_get::<bool, _>("lost_to_restore")? {
        return Err(Error::Conflict);
    }
    let intent = Intent::parse(&command.try_get::<String, _>("intent")?).ok_or(Error::Encoding)?;
    if command.try_get::<Uuid, _>("sanction_stream_id")? != receipt.sanction_stream_id
        || !receipt.fits(intent)
    {
        return Err(Error::Invalid);
    }
    if command.try_get::<String, _>("command_digest")? != receipt.command_digest {
        return Err(Error::Conflict);
    }
    let stored: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT result FROM support_enforcement_current_results WHERE operation_id=$1 AND receipt_revision=$2",
    )
    .bind(receipt.operation_id)
    .bind(receipt.receipt_revision)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(stored) = stored {
        return if stored == bytes {
            Ok(())
        } else {
            Err(Error::Conflict)
        };
    }
    if !receipt.confirms_command(command.try_get("decision_revision")?) {
        return Err(Error::Invalid);
    }
    let terminal: Option<i32> = sqlx::query_scalar(
        "SELECT receipt_revision FROM support_enforcement_current_results WHERE operation_id=$1 AND terminal",
    )
    .bind(receipt.operation_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(terminal) = terminal
        && (receipt.receipt_revision > terminal || receipt.terminal())
    {
        return Err(Error::Conflict);
    }
    // A terminal result must remain the highest receipt. The command row lock
    // serializes this check with every other receipt for the operation.
    if receipt.terminal()
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM support_enforcement_current_results WHERE operation_id=$1 AND receipt_revision>$2)",
        )
        .bind(receipt.operation_id)
        .bind(receipt.receipt_revision)
        .fetch_one(&mut *tx)
        .await?
    {
        return Err(Error::Conflict);
    }
    let epoch: Option<i64> = command.try_get("result_epoch")?;
    // A fresh epoch can reuse a revision from an older generation. Evidence
    // from the same or a later generation still owns its revision.
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM support_enforcement_result_history
                        WHERE operation_id=$1 AND receipt_revision=$2
                          AND superseded_by_restore_event_id IS NOT NULL
                          AND ($4::bigint IS NULL OR recovery_generation >= $3))",
    )
    .bind(receipt.operation_id)
    .bind(receipt.receipt_revision)
    .bind(receipt.recovery_generation)
    .bind(epoch)
    .fetch_one(&mut *tx)
    .await?
    {
        return Err(Error::Conflict);
    }
    let sql = match epoch {
        Some(_) => "INSERT INTO support_enforcement_replacement_results
                      (operation_id,receipt_revision,state,terminal,result,result_digest,result_epoch)
                    VALUES ($1,$2,$3,$4,$5,$6,$7)",
        None => "INSERT INTO support_enforcement_results
                   (operation_id,receipt_revision,state,terminal,result,result_digest)
                 VALUES ($1,$2,$3,$4,$5,$6)",
    };
    let mut insert = sqlx::query(sql)
        .bind(receipt.operation_id)
        .bind(receipt.receipt_revision)
        .bind(&receipt.state)
        .bind(receipt.terminal())
        .bind(bytes)
        .bind(digest(bytes));
    if let Some(epoch) = epoch {
        insert = insert.bind(epoch);
    }
    insert.execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
pub(super) async fn ingest_test_receipt(pool: &PgPool, body: &[u8]) -> Result<(), Error> {
    let value = canonical::decode_canonical(body, MAX_RESULT, 4, &RESULT_SHAPE)
        .map_err(|_| Error::Invalid)?;
    let receipt = Receipt::decode(&value)?;
    ingest(pool, &receipt, body).await
}

pub(super) struct Budget(Mutex<(Instant, u32)>);
impl Budget {
    pub(super) fn new() -> Self {
        Self(Mutex::new((Instant::now(), 0)))
    }
    fn take(&self, limit: u32) -> Option<bool> {
        let mut rate = self.0.lock().ok()?;
        if rate.0.elapsed() >= Duration::from_secs(60) {
            *rate = (Instant::now(), 0);
        }
        if rate.1 >= limit {
            return Some(false);
        }
        rate.1 += 1;
        Some(true)
    }
}

struct Shared {
    pool: PgPool,
    limit: u32,
    reader: Budget,
    results: Budget,
    reader_probe: Router,
    results_probe: Router,
}

pub(super) fn policy(enabled: bool, group: &str, max: usize, json: JsonRule) -> RoutePolicy {
    RoutePolicy {
        enabled,
        group: group.into(),
        max_body_bytes: max,
        max_json_depth: 4,
        json,
    }
}

/// `identities` is the complete process map: it must hold the dedicated
/// reader and results bindings and every other internal binding (§1.2).
pub fn router(pool: PgPool, settings: Settings, identities: Arc<IdentityMap>) -> Router {
    let shared = Arc::new(Shared {
        pool,
        limit: settings.requests_per_minute,
        reader: Budget::new(),
        results: Budget::new(),
        reader_probe: probe(&identities, settings.reader_enabled, READER_GROUP),
        results_probe: probe(&identities, settings.results_enabled, RESULTS_GROUP),
    });
    let reader = guard::protect(
        Router::new()
            .route(STREAM_PATH, post(stream))
            .route(COMMAND_PATH, post(command))
            .route(RECONCILE_PATH, post(reconcile)),
        identities.clone(),
        policy(settings.reader_enabled, READER_GROUP, 256, JsonRule::Object),
    );
    let results = guard::protect(
        Router::new().route(RESULTS_PATH, post(result)),
        identities,
        policy(
            settings.results_enabled,
            RESULTS_GROUP,
            MAX_RESULT,
            JsonRule::Canonical(&RESULT_SHAPE),
        ),
    );
    reader
        .merge(results)
        .with_state(shared.clone())
        .route_layer(middleware::from_fn_with_state(shared, peer))
        .layer(middleware::from_fn(response_headers))
}

async fn peer(State(shared): State<Arc<Shared>>, request: Request, next: Next) -> Response {
    if request.uri().path() == RESULTS_PATH {
        admitted(
            &shared.results_probe,
            &shared.results,
            shared.limit,
            request,
            next,
        )
        .await
    } else {
        admitted(
            &shared.reader_probe,
            &shared.reader,
            shared.limit,
            request,
            next,
        )
        .await
    }
}

/// A body-independent route behind the shared guard, for [`admitted`].
pub(super) fn probe(identities: &Arc<IdentityMap>, enabled: bool, group: &str) -> Router {
    guard::protect(
        Router::new().route("/", post(|| async { StatusCode::NO_CONTENT })),
        identities.clone(),
        policy(enabled, group, 2, JsonRule::Object),
    )
}

/// The §1.3 order: flag and identity through `probe`, then the peer budget, then
/// transport and body in the guarded route itself.
pub(super) async fn admitted(
    target: &Router,
    budget: &Budget,
    limit: u32,
    request: Request,
    next: Next,
) -> Response {
    let mut probe = Request::new(Body::from("{}"));
    *probe.method_mut() = Method::POST;
    probe.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Some(client) = request.extensions().get::<VerifiedClient>() {
        probe.extensions_mut().insert(client.clone());
    }
    let auth = match target.clone().oneshot(probe).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    if auth.status() != StatusCode::NO_CONTENT {
        return guard::failure(auth.status());
    }
    match budget.take(limit) {
        Some(true) => {}
        Some(false) => {
            let mut response = guard::failure(StatusCode::TOO_MANY_REQUESTS);
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            return response;
        }
        None => return guard::failure(StatusCode::SERVICE_UNAVAILABLE),
    }
    if request.uri().query().is_some() {
        return guard::failure(StatusCode::BAD_REQUEST);
    }
    let response = next.run(request).await;
    // An oversized body is malformed (§1.4), whether by Content-Length or stream.
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return guard::failure(StatusCode::BAD_REQUEST);
    }
    response
}

pub(super) async fn response_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if response.status() != StatusCode::OK {
        *response.body_mut() = Body::empty();
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, private"),
    );
    response
}

fn json(bytes: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}
pub(super) fn answer(
    outcome: Result<Result<Vec<u8>, Error>, tokio::time::error::Elapsed>,
) -> Response {
    match outcome {
        Ok(Ok(bytes)) => json(bytes),
        Ok(Err(Error::Invalid)) => guard::failure(StatusCode::BAD_REQUEST),
        Ok(Err(Error::NotFound)) => guard::failure(StatusCode::NOT_FOUND),
        Ok(Err(Error::Conflict | Error::Stale)) => guard::failure(StatusCode::CONFLICT),
        _ => guard::failure(StatusCode::SERVICE_UNAVAILABLE),
    }
}
pub(super) const TIMEOUT: Duration = Duration::from_secs(3);

async fn stream(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let Some(Ok(page)) = request
        .extensions()
        .get::<Value>()
        .map(|v| Page::decode(v, "oteryn.enforcement_command_stream_request.v1"))
    else {
        return guard::failure(StatusCode::BAD_REQUEST);
    };
    answer(tokio::time::timeout(TIMEOUT, read_stream(&shared.pool, page)).await)
}
async fn reconcile(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let Some(Ok(page)) = request
        .extensions()
        .get::<Value>()
        .map(|v| Page::decode(v, "oteryn.enforcement_reconcile_request.v1"))
    else {
        return guard::failure(StatusCode::BAD_REQUEST);
    };
    answer(tokio::time::timeout(TIMEOUT, read_reconcile(&shared.pool, page)).await)
}
async fn command(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let decoded = request.extensions().get::<Value>().map(|value| {
        exact(value, &["schema", "operation_id"])?;
        if string(value.get("schema"))? != "oteryn.enforcement_command_read_request.v1" {
            return Err(Error::Invalid);
        }
        uuid7(value.get("operation_id"))
    });
    let Some(Ok(operation_id)) = decoded else {
        return guard::failure(StatusCode::BAD_REQUEST);
    };
    let read = async {
        read_command(&shared.pool, operation_id)
            .await?
            .ok_or(Error::NotFound)
    };
    answer(tokio::time::timeout(TIMEOUT, read).await)
}
async fn result(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let Some(value) = request.extensions().get::<Value>() else {
        return guard::failure(StatusCode::BAD_REQUEST);
    };
    let Ok(receipt) = Receipt::decode(value) else {
        return guard::failure(StatusCode::BAD_REQUEST);
    };
    // The guard admitted only canonical bytes, so re-encoding yields them exactly.
    let Ok(bytes) = canonical::encode(value) else {
        return guard::failure(StatusCode::BAD_REQUEST);
    };
    let write = async {
        ingest(&shared.pool, &receipt, &bytes).await?;
        Ok(br#"{"schema":"oteryn.enforcement_result_ack.v1","result":"accepted"}"#.to_vec())
    };
    answer(tokio::time::timeout(TIMEOUT, write).await)
}

/// Browser actions use the same profile switches as the internal command
/// stream. The caller also verifies that both mTLS purposes are operational.
pub fn configured_browser(
    pool: PgPool,
    profiles: Profiles,
) -> Result<Router, Box<dyn std::error::Error>> {
    let authority = std::env::var("OTERYN_LCFA_SOURCE_AUTHORITY")
        .ok()
        .filter(|authority| {
            !authority.is_empty() && std::env::var("OTERYN_LCFA_ENABLED").as_deref() == Ok("true")
        });
    oteryn_admin::console::enforcement::configured_router(
        pool,
        BrowserJournal {
            profiles,
            policy_revision: configured_policy_revision(&|key| std::env::var(key).ok()),
            authority,
        },
    )
}

use oteryn_admin::console::enforcement::{
    Action, Backend, Decision, Error as BrowserError, Profile as BrowserProfile, Restriction,
    StateLabel, Target,
};

struct BrowserJournal {
    profiles: Profiles,
    policy_revision: Option<i64>,
    authority: Option<String>,
}

/// The configured enforcement policy revision shared by every staff surface.
/// The staff and Game names must agree when both are set, and each value is a
/// canonical positive integer: "05" and "+5" are refused.
pub(crate) fn configured_policy_revision(lookup: &dyn Fn(&str) -> Option<String>) -> Option<i64> {
    let parse = |value: String| {
        value
            .parse::<i64>()
            .ok()
            .filter(|revision| *revision > 0 && revision.to_string() == value)
    };
    match (
        lookup("PORTAL_STAFF_ENFORCEMENT_POLICY_REVISION"),
        lookup("PORTAL_GAME_ENFORCEMENT_POLICY_REVISION"),
    ) {
        (Some(staff), Some(game)) if staff == game => parse(staff),
        (Some(value), None) | (None, Some(value)) => parse(value),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct StaffIssuer {
    pool: PgPool,
    profiles: Profiles,
    policy_revision: i64,
    notifications: Arc<oteryn_notify::Notifications>,
}

impl StaffIssuer {
    pub(crate) fn configured_from(
        pool: PgPool,
        profiles: Profiles,
        notifications: Arc<oteryn_notify::Notifications>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let policy_revision = configured_policy_revision(lookup)?;
        Some(Self {
            pool,
            profiles,
            policy_revision,
            notifications,
        })
    }
}

async fn staff_password_confirmation(
    tx: &mut Transaction<'_, Postgres>,
    actor: oteryn_admin::rbac::CheckContext,
) -> Result<(), StaffError> {
    let proof = actor.session_proof.ok_or(StaffError::Denied)?;
    let confirmed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE id_hash=$1 AND account_id=$2
             AND sudo_until>clock_timestamp())",
    )
    .bind(proof.session_hash.as_slice())
    .bind(actor.account)
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| StaffError::Unavailable)?;
    if confirmed {
        Ok(())
    } else {
        Err(StaffError::Denied)
    }
}

impl oteryn_admin::support::GameSanctionIssuer for StaffIssuer {
    fn profiles(&self) -> &[oteryn_admin::support::GameSanctionProfile] {
        use oteryn_admin::support::GameSanctionProfile::{Jail, Mute};
        match (
            self.profiles.enabled(Profile::Mute),
            self.profiles.enabled(Profile::Jail),
        ) {
            (true, true) => &[Mute, Jail],
            (true, false) => &[Mute],
            (false, true) => &[Jail],
            (false, false) => &[],
        }
    }

    fn issue<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        actor: oteryn_admin::rbac::CheckContext,
        request_key: Uuid,
        sanction: &'a oteryn_admin::support::GameSanction,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), StaffError>> + Send + 'a>>
    {
        Box::pin(async move {
            use oteryn_admin::{
                audit::{self, AuditContext, Entry},
                rbac::{Authorizer, Error as RbacError, GamePermissionFlags, Permission},
                support::GameSanctionProfile,
                web::PortalIdentity,
            };
            use serde_json::json;

            let profile = match sanction.profile {
                GameSanctionProfile::Mute => BrowserProfile::Mute,
                GameSanctionProfile::Jail => BrowserProfile::Jail,
            };
            if !self.profiles.enabled(profile.into()) {
                return Err(StaffError::NotFound);
            }
            let auth = Authorizer::new(
                self.pool.clone(),
                PortalIdentity::configured(self.pool.clone()),
            )
            .with_game_flags(GamePermissionFlags {
                enabled: true,
                deploy: false,
            });
            for permission in [
                Permission::GameSanctionRead,
                Permission::GameSanctionEnforce,
            ] {
                auth.check_in(tx, actor, permission)
                    .await
                    .map_err(|error| match error {
                        RbacError::Storage(_) => StaffError::Unavailable,
                        _ => StaffError::Denied,
                    })?;
            }
            staff_password_confirmation(tx, actor).await?;
            prove_ownership(tx, sanction.target, sanction.character)
                .await
                .map_err(|_| StaffError::Unavailable)?;
            sqlx::query(
                "SELECT position FROM support_sanction_export_counter WHERE singleton FOR UPDATE",
            )
            .fetch_one(&mut **tx)
            .await
            .map_err(|_| StaffError::Unavailable)?;
            lock_publication(tx)
                .await
                .map_err(|_| StaffError::Unavailable)?;
            let reason = sanction.public_reason.trim();
            let notes = sanction.moderator_notes.trim();
            let fingerprint = hex::encode(Sha256::digest(
                json!([
                    sanction.target,
                    sanction.character,
                    profile.name(),
                    sanction.reason_code.get(),
                    sanction.effective_at,
                    sanction.expires_at,
                    reason,
                    notes,
                ])
                .to_string()
                .as_bytes(),
            ));
            let replay: Option<bool> = sqlx::query_scalar(
                "SELECT COALESCE(a.actor=$2 AND a.after->>'staff_request_digest'=$3,false)
                 FROM support_enforcement_commands c LEFT JOIN audit_log a
                   ON a.request_id=c.operation_id AND a.action='game.enforcement.requested'
                 WHERE c.operation_id=$1",
            )
            .bind(request_key)
            .bind(actor.account)
            .bind(&fingerprint)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| StaffError::Unavailable)?;
            if let Some(replay) = replay {
                return if replay {
                    staff_password_confirmation(tx, actor).await
                } else {
                    Err(StaffError::Conflict)
                };
            }
            let previous = latest(tx, sanction.target, sanction.character, profile)
                .await
                .map_err(|_| StaffError::Unavailable)?;
            if previous.is_some_and(|row| !row.actions().contains(&Action::Apply)) {
                return Err(StaffError::Conflict);
            }
            let now = database_now(tx)
                .await
                .map_err(|_| StaffError::Unavailable)?;
            if sanction.expires_at * 1000 <= now {
                return Err(StaffError::Invalid);
            }
            let mut command = Command {
                operation_id: request_key,
                sanction_stream_id: Uuid::now_v7(),
                intent: Intent::Apply,
                profile: profile.into(),
                decision_revision: 1,
                prior_decision_revision: None,
                policy_revision: self.policy_revision,
                account_id: sanction.target,
                character_id: sanction.character,
                effective_at_ms: Some(sanction.effective_at * 1000),
                expires_at_ms: Some(sanction.expires_at * 1000),
                reason_code: Some(sanction.reason_code.get()),
                decided_at_ms: now,
                audit_ref: Uuid::nil(),
                correlation_id: request_key,
            };
            command.decision_revision =
                persist_platform_sanction(tx, &command, actor.account, Some((reason, notes)))
                    .await
                    .map_err(|_| StaffError::Unavailable)?;
            command.audit_ref = audit::append(tx, Entry {
                context: AuditContext { actor: Some(actor.account), request_id: request_key },
                action: "game.enforcement.requested",
                target: &command.sanction_stream_id.to_string(),
                before: serde_json::Value::Null,
                after: json!({"staff_request_digest":fingerprint,"operation_id":request_key,
                    "character_id":sanction.character,"profile":profile.name(),"intent":"APPLY",
                    "reason_code":sanction.reason_code.get(),"effective_until_ms":command.expires_at_ms,
                    "decision_revision":command.decision_revision,"state":"pending"}),
            }).await.map_err(|_| StaffError::Unavailable)?;
            persist_typed_decision(tx, &command)
                .await
                .map_err(|_| StaffError::Unavailable)?;
            match record(tx, &self.profiles, &command).await {
                Ok(Some(_)) => {
                    crate::tickets::staff::notify(
                        tx,
                        Some(&self.notifications),
                        sanction.target,
                        |locale| {
                            let label = crate::reports::web::Locale::from(locale).text("active");
                            format!("{label}: {reason}")
                        },
                    )
                    .await?;
                    staff_password_confirmation(tx, actor).await
                }
                Err(Error::Conflict | Error::Stale) => Err(StaffError::Conflict),
                _ => Err(StaffError::Unavailable),
            }
        })
    }
}

impl From<BrowserProfile> for Profile {
    fn from(profile: BrowserProfile) -> Self {
        match profile {
            BrowserProfile::Mute => Self::Mute,
            BrowserProfile::Jail => Self::Jail,
        }
    }
}

impl From<Action> for Intent {
    fn from(action: Action) -> Self {
        match action {
            Action::Apply => Self::Apply,
            Action::Replace => Self::Replace,
            Action::Revoke => Self::Revoke,
        }
    }
}

#[derive(sqlx::FromRow)]
struct Latest {
    position: i64,
    operation_id: Uuid,
    sanction_stream_id: Uuid,
    decision_revision: i64,
    intent: String,
    state: Option<String>,
    receipt_revision: Option<i32>,
    result_digest: Option<Vec<u8>>,
    expiry_blocked: bool,
    expiry_apply_refused: bool,
    stream_state: Option<String>,
    result_code: Option<String>,
    accepted_revision: Option<i64>,
    received_at: Option<String>,
    effective_until_ms: Option<i64>,
    platform_status: Option<String>,
    typed_revision: Option<i64>,
    confirmed_revision: Option<i64>,
    confirmed: Option<String>,
    confirmed_until_ms: Option<i64>,
    confirmed_received_at: Option<String>,
}

// Both staff views use the same receipt projection. The dossier selects the
// latest stream for a target, while an appeal remains tied to its own stream.
// EXPIRE has its own operation ID and shares the timed decision's revision.
// Use current receipts so a restore can supersede the refusal.
macro_rules! latest_projection {
    () => {
        "SELECT c.position,c.operation_id,c.sanction_stream_id,c.decision_revision,c.intent,r.state,
            r.receipt_revision,decode(r.result_digest,'hex') AS result_digest,
            (d.expiry_blocked_by IS NOT NULL OR EXISTS (
                SELECT 1 FROM support_enforcement_commands expiry
                JOIN support_enforcement_current_results refused
                  ON refused.operation_id=expiry.operation_id AND refused.terminal AND refused.state='REJECTED'
                WHERE h.state IN ('APPLIED','REPLACED') AND d.expires_at_ms IS NOT NULL
                  AND expiry.sanction_stream_id=d.sanction_id
                  AND expiry.decision_revision=d.decision_revision AND expiry.intent='EXPIRE'
                  AND NOT EXISTS (
                      SELECT 1 FROM support_enforcement_commands retry
                      WHERE retry.sanction_stream_id=expiry.sanction_stream_id
                        AND retry.decision_revision=expiry.decision_revision AND retry.intent='EXPIRE'
                        AND retry.position>expiry.position
                  )
                  AND convert_from(refused.result,'UTF8')::jsonb @> jsonb_build_object(
                      'stream_state','ACTIVE','accepted_decision_revision',d.decision_revision
                  )
            )) AS expiry_blocked,
            (c.intent='EXPIRE' AND (r.state IS NULL OR r.state='ACCEPTED_PENDING') AND EXISTS (
                SELECT 1 FROM support_enforcement_commands p
                JOIN support_enforcement_current_results refusal ON refusal.operation_id=p.operation_id
                WHERE p.sanction_stream_id=c.sanction_stream_id
                  AND p.decision_revision=c.decision_revision AND p.position<c.position
                  AND p.intent='APPLY' AND refusal.terminal AND refusal.state='REJECTED'
                  AND convert_from(refusal.result,'UTF8')::jsonb->>'stream_state'='NONE'
                  AND convert_from(refusal.result,'UTF8')::jsonb->>'accepted_decision_revision'='0'
            )) AS expiry_apply_refused,
            r.body->>'stream_state' AS stream_state,r.body->>'result_code' AS result_code,
            (r.body->>'accepted_decision_revision')::bigint AS accepted_revision,
            to_char(r.received_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS received_at,
            (r.body->>'effective_until_ms')::bigint AS effective_until_ms,
            CASE WHEN t.id IS NULL THEN s.status
                 WHEN t.command_revision=c.decision_revision
                    AND (t.account_id,t.character_id,t.profile)=(c.account_id,c.character_id,c.profile)
                 THEN CASE WHEN t.revoked THEN 'revoked' ELSE 'active' END
            END AS platform_status,
            t.revision AS typed_revision,
            h.decision_revision AS confirmed_revision,h.state AS confirmed,
            h.effective_until_ms AS confirmed_until_ms,
            to_char(h.received_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS confirmed_received_at
         FROM stream_head c
         LEFT JOIN sanctions s ON s.id=c.sanction_stream_id
         LEFT JOIN support_enforcement_decisions t ON t.id=c.sanction_stream_id
         LEFT JOIN LATERAL (
            SELECT state,received_at,receipt_revision,result_digest,convert_from(result,'UTF8')::jsonb AS body
            FROM support_enforcement_current_results WHERE operation_id=c.operation_id
              AND convert_from(result,'UTF8')::jsonb->>'command_digest'=c.command_digest
            ORDER BY receipt_revision DESC LIMIT 1
         ) r ON true
         LEFT JOIN LATERAL (
            SELECT p.decision_revision,h.state,h.received_at,
                (convert_from(h.result,'UTF8')::jsonb->>'effective_until_ms')::bigint AS effective_until_ms
            FROM support_enforcement_commands p
            JOIN support_enforcement_current_results h ON h.operation_id=p.operation_id
            WHERE p.sanction_stream_id=c.sanction_stream_id
              AND p.decision_revision IN (
                CASE WHEN r.state IS DISTINCT FROM 'ACCEPTED_PENDING'
                    THEN (r.body->>'accepted_decision_revision')::bigint END,
                CASE WHEN c.intent='EXPIRE' THEN c.decision_revision
                    ELSE (convert_from(c.command,'UTF8')::jsonb->>'prior_decision_revision')::bigint END
              )
              AND h.terminal AND h.state<>'REJECTED'
            ORDER BY p.decision_revision DESC,p.position DESC LIMIT 1
         ) h ON true
         LEFT JOIN support_character_enforcement_decisions d
           ON d.sanction_id=c.sanction_stream_id AND d.decision_revision=h.decision_revision"
    };
}

async fn latest(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    character: Uuid,
    profile: BrowserProfile,
) -> Result<Option<Latest>, sqlx::Error> {
    sqlx::query_as(concat!(
        "WITH stream_head AS (
            SELECT * FROM support_enforcement_commands
            WHERE account_id=$1 AND character_id=$2 AND profile=$3
            ORDER BY position DESC LIMIT 1
         ) ",
        latest_projection!()
    ))
    .bind(account)
    .bind(character)
    .bind(profile.name())
    .fetch_optional(&mut **tx)
    .await
}

async fn latest_for_stream(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<Latest>, sqlx::Error> {
    sqlx::query_as(concat!(
        "WITH stream_head AS (
            SELECT * FROM support_enforcement_commands
            WHERE sanction_stream_id=$1 ORDER BY position DESC LIMIT 1
         ) ",
        latest_projection!()
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
}

/// Resolve the Game predecessor after a refused correction in the appeal's
/// publication transaction. Keep the receipt current through journal append.
pub(super) async fn refused_correction_active_revision(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<i64>, super::Error> {
    restore::lock_restore(tx, false)
        .await
        .map_err(|error| match error {
            Error::Storage(error) => super::Error::Storage(error),
            _ => super::Error::Unavailable,
        })?;
    // N009 must precede the journal counter, as in console corrections.
    sqlx::query("SELECT position FROM support_sanction_export_counter WHERE singleton FOR UPDATE")
        .execute(&mut **tx)
        .await?;
    lock_publication(tx).await?;
    Ok(latest_for_stream(tx, id).await?.and_then(|head| {
        if matches!(head.intent.as_str(), "REPLACE" | "REVOKE")
            && head.state.as_deref() == Some("REJECTED")
            && head.stream_state.as_deref() == Some("ACTIVE")
            && matches!(head.confirmed_state(), StateLabel::Applied)
            && head.confirmed_revision == head.accepted_revision
        {
            head.confirmed_revision
        } else {
            None
        }
    }))
}

pub(crate) async fn staff_appeal_state(
    pool: &PgPool,
    id: Uuid,
    version: i64,
    settings: Settings,
) -> Result<Option<CharacterEnforcement>, StaffError> {
    let mut tx = pool.begin().await.map_err(|_| StaffError::Unavailable)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(|_| StaffError::Unavailable)?;
    let (current, account, character, profile, managed_by_console, typed, command_revision): (
        i64,
        Uuid,
        Option<Uuid>,
        Option<String>,
        bool,
        bool,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT q.lock_version,q.account_id,coalesce(s.enforcement_character_id,q.character_id),
                coalesce(s.enforcement_profile,q.profile),s.enforcement_profile IS NOT NULL,
                d.id IS NOT NULL,d.command_revision
         FROM support_staff_sanction_queue q
         LEFT JOIN sanctions s ON s.id=q.id AND s.account_id=q.account_id
         LEFT JOIN support_enforcement_decisions d ON d.id=q.id
         WHERE q.id=$1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| StaffError::Unavailable)?
    .ok_or(StaffError::NotFound)?;
    if current != version {
        return Err(StaffError::Conflict);
    }
    let Some(character_id) = character else {
        return Ok(None);
    };
    let (profile, game_profile) = match profile.as_deref() {
        Some("MUTE") => (EnforcementProfile::Mute, Profile::Mute),
        Some("JAIL") => (EnforcementProfile::Jail, Profile::Jail),
        _ => return Err(StaffError::Unavailable),
    };
    let head: Option<Latest> = sqlx::query_as(concat!(
        "WITH stream_head AS (
            SELECT * FROM support_enforcement_commands
            WHERE sanction_stream_id=$1 AND account_id=$2 AND character_id=$3 AND profile=$4
              AND (NOT $5 OR decision_revision=$6)
            ORDER BY decision_revision DESC,position DESC LIMIT 1
         ) ",
        latest_projection!()
    ))
    .bind(id)
    .bind(account)
    .bind(character_id)
    .bind(profile.as_str())
    .bind(typed)
    .bind(command_revision)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| StaffError::Unavailable)?;
    tx.commit().await.map_err(|_| StaffError::Unavailable)?;
    // Mirror the acceptance checks of the GM appeal revocation.
    let game_appeal = managed_by_console.then(|| {
        use oteryn_admin::support::GameAppeal;
        // Game holding nothing needs no revocation, whatever the profile switch says.
        let prior = head
            .as_ref()
            .filter(|head| {
                head.state
                    .as_deref()
                    .is_some_and(|state| state != "ACCEPTED_PENDING")
            })
            .and_then(|head| {
                game_appeal_prior(head.stream_state.as_deref(), head.accepted_revision).ok()
            });
        match prior {
            Some(None) => GameAppeal::Ready,
            _ if !settings.allows_profile(game_profile) => GameAppeal::ProfileDisabled,
            Some(Some(_)) => GameAppeal::Ready,
            None => GameAppeal::AwaitingResult,
        }
    });
    let confirmed = head
        .as_ref()
        .map_or(StateLabel::Unconfirmed, Latest::confirmed_state);
    let outcome = match head {
        Some(head) => head.staff_outcome()?,
        None if command_revision.is_none() => EnforcementOutcome::PlatformLocal,
        None => return Err(StaffError::Unavailable),
    };
    Ok(Some(CharacterEnforcement {
        character_id,
        profile,
        outcome,
        confirmed,
        game_appeal,
        staff_editable: typed
            && !managed_by_console
            && (command_revision.is_none() || settings.allows_profile(game_profile)),
    }))
}

/// The Game revision a GM appeal revokes; `None` when Game holds nothing.
pub(super) fn game_appeal_prior(
    state: Option<&str>,
    revision: Option<i64>,
) -> Result<Option<i64>, StaffError> {
    match (state, revision) {
        (Some("ACTIVE"), Some(prior)) => Ok(Some(prior)),
        (Some("REVOKED" | "EXPIRED" | "NONE"), _) => Ok(None),
        _ => Err(StaffError::Conflict),
    }
}

impl Latest {
    fn staff_outcome(self) -> Result<EnforcementOutcome, StaffError> {
        if self.receipt_revision.is_none() && self.state.is_none() && self.result_digest.is_none() {
            return Ok(EnforcementOutcome::Pending);
        }
        let state = match self.state.as_deref().ok_or(StaffError::Unavailable)? {
            "ACCEPTED_PENDING" => EnforcementResultState::AcceptedPending,
            "APPLIED" => EnforcementResultState::Applied,
            "REPLACED" => EnforcementResultState::Replaced,
            "REVOKED" => EnforcementResultState::Revoked,
            "EXPIRED" => EnforcementResultState::Expired,
            "REJECTED" => EnforcementResultState::Rejected,
            _ => return Err(StaffError::Unavailable),
        };
        let receipt_revision = self
            .receipt_revision
            .and_then(|revision| u16::try_from(revision).ok())
            .and_then(std::num::NonZeroU16::new)
            .ok_or(StaffError::Unavailable)?;
        let result_digest = self
            .result_digest
            .and_then(|digest| digest.try_into().ok())
            .ok_or(StaffError::Unavailable)?;
        Ok(EnforcementOutcome::StoredResult(StoredEnforcementResult {
            receipt_revision,
            result_digest,
            state,
        }))
    }

    fn actions(&self) -> &'static [Action] {
        if matches!(self.state.as_deref(), None | Some("ACCEPTED_PENDING")) {
            // EXPIRE stays pending on this stream. A terminal APPLY refusal
            // permits a fresh stream if Game has no accepted decision here.
            if self.expiry_apply_refused
                && self.confirmed.is_none()
                && matches!(self.accepted_revision, None | Some(0))
            {
                return &[Action::Apply];
            }
            return &[];
        }
        if self.accepted_revision == Some(0)
            && self.stream_state.as_deref() == Some("NONE")
            && self.confirmed.is_none()
            && self.state.as_deref() == Some("REJECTED")
        {
            return &[Action::Apply];
        }
        if self.confirmed_revision.is_none() || self.confirmed_revision != self.accepted_revision {
            return &[];
        }
        match (self.stream_state.as_deref(), self.confirmed.as_deref()) {
            (Some("REVOKED"), Some("REVOKED")) | (Some("EXPIRED"), Some("EXPIRED")) => {
                &[Action::Apply]
            }
            (Some("ACTIVE"), Some("APPLIED" | "REPLACED")) => match self.platform_status.as_deref()
            {
                Some("revoked") => &[Action::Revoke],
                Some("active") if self.expiry_blocked => &[Action::Revoke],
                Some("active") => &[Action::Replace, Action::Revoke],
                _ => &[],
            },
            _ => &[],
        }
    }

    fn request_state(&self) -> StateLabel {
        self.state
            .as_deref()
            .map_or(StateLabel::Pending, operation_state)
    }

    fn confirmed_state(&self) -> StateLabel {
        self.confirmed
            .as_deref()
            .map_or(StateLabel::Unconfirmed, operation_state)
    }
}

fn operation_state(state: &str) -> StateLabel {
    match state {
        "APPLIED" | "REPLACED" => StateLabel::Applied,
        "REVOKED" => StateLabel::Revoked,
        "EXPIRED" => StateLabel::Expired,
        "REJECTED" => StateLabel::Refused,
        _ => StateLabel::Pending,
    }
}

fn utc(ms: Option<i64>) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms?) * 1_000_000)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

// Match the character receipt order (restore, issuance, feed, command rows).
// The caller already holds the account locks. Shed on either fence rather than
// wait behind a restore or transfer that may need an account lock in turn.
pub(crate) async fn lock_ownership(
    connection: &mut sqlx::PgConnection,
) -> Result<(), BrowserError> {
    let restore = sqlx::query_scalar::<_, i16>(
        "SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE NOWAIT",
    )
    .fetch_optional(&mut *connection)
    .await?;
    if restore.is_none()
        || !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock_shared(22005160000)")
            .fetch_one(&mut *connection)
            .await?
        || sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM character_restore_notices WHERE acknowledged_at IS NULL)",
        )
        .fetch_one(&mut *connection)
        .await?
    {
        return Err(BrowserError::Unavailable);
    }
    if sqlx::query("SELECT 1 FROM account_character_feed WHERE id=1 FOR SHARE NOWAIT")
        .fetch_optional(&mut *connection)
        .await?
        .is_none()
    {
        return Err(BrowserError::Unavailable);
    }
    Ok(())
}

pub(super) async fn prove_ownership(
    connection: &mut sqlx::PgConnection,
    account: Uuid,
    character: Uuid,
) -> Result<(), BrowserError> {
    match oteryn_playerdata::authority::ownership(connection, account, character).await {
        Ok(oteryn_playerdata::authority::Ownership::Owner(_)) => Ok(()),
        _ => Err(BrowserError::Unavailable),
    }
}

impl Backend for BrowserJournal {
    async fn candidate_account(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        character: Uuid,
    ) -> Result<Uuid, BrowserError> {
        let accounts = sqlx::query_scalar::<_, Uuid>(
            "SELECT c.account_id FROM account_characters c
             JOIN accounts a ON a.id=c.account_id AND a.status='active'
             WHERE c.character_id=$1 ORDER BY c.account_id LIMIT 2",
        )
        .bind(character)
        .fetch_all(&mut **tx)
        .await?;
        match accounts.as_slice() {
            [account] => Ok(*account),
            [] => Err(BrowserError::NotFound),
            _ => Err(BrowserError::Unavailable),
        }
    }

    async fn lock_resources(
        &self,
        connection: &mut sqlx::PgConnection,
    ) -> Result<(), BrowserError> {
        lock_ownership(connection).await
    }

    async fn target(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        character: Uuid,
    ) -> Result<Target, BrowserError> {
        let authority = self.authority.as_deref().ok_or(BrowserError::Unavailable)?;
        // This is the LCFA character-to-account lookup. Hold the same feed lock
        // as LCFA readers so a snapshot or epoch cannot change during submission.
        let epoch: Option<String> = sqlx::query_scalar(
            "SELECT CASE WHEN highest_epoch=watermark_epoch AND source_authority=$1
                AND complete_through BETWEEN floor(extract(epoch FROM clock_timestamp()))::bigint-29
                    AND floor(extract(epoch FROM clock_timestamp()))::bigint+1 THEN highest_epoch END
             FROM account_character_feed WHERE id=1 FOR SHARE",
        ).bind(authority).fetch_one(&mut **tx).await?;
        let epoch = epoch.ok_or(BrowserError::Unavailable)?;
        // Test uniqueness before using any snapshot. An invalid or missing
        // snapshot is still an ownership claim and cannot grant authority.
        let claims: Vec<(Uuid, String, bool)> = sqlx::query_as(
            "SELECT c.account_id,c.name,
                 COALESCE(c.availability='AVAILABLE' AND NOT s.invalid
                     AND s.projection_epoch=$2 AND s.source_authority=$3,false)
             FROM account_characters c
             JOIN accounts a ON a.id=c.account_id AND a.status='active'
             LEFT JOIN account_character_snapshots s ON s.account_id=c.account_id
             WHERE c.character_id=$1 ORDER BY c.account_id LIMIT 2",
        )
        .bind(character)
        .bind(epoch)
        .bind(authority)
        .fetch_all(&mut **tx)
        .await?;
        match claims.as_slice() {
            [(account, name, true)] if super::valid_id(*account).is_ok() => Ok(Target {
                account: *account,
                character,
                name: name.clone(),
            }),
            [] => Err(BrowserError::NotFound),
            _ => Err(BrowserError::Unavailable),
        }
    }

    async fn prove_owner(
        &self,
        connection: &mut sqlx::PgConnection,
        target: &Target,
    ) -> Result<(), BrowserError> {
        prove_ownership(connection, target.account, target.character).await
    }

    async fn restrictions(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        target: &Target,
    ) -> Result<Vec<Restriction>, BrowserError> {
        let mut restrictions = Vec::new();
        for profile in BrowserProfile::ALL {
            let enabled = self.profiles.enabled(profile.into());
            // Only a new restriction needs the configured policy; corrections
            // keep the policy of the decision Game accepted.
            let available = |actions: &'static [Action]| {
                if !enabled || (self.policy_revision.is_none() && actions.contains(&Action::Apply))
                {
                    &[][..]
                } else {
                    actions
                }
            };
            let actions = available(&[Action::Apply]);
            let mut row = Restriction {
                profile,
                version: 0,
                operation: None,
                state: StateLabel::None,
                current: StateLabel::Unconfirmed,
                expiry_pending: false,
                expiry_blocked: false,
                received_at: None,
                current_received_at: None,
                effective_until: None,
                result_code: None,
                actions,
            };
            if let Some(last) = latest(tx, target.account, target.character, profile).await? {
                row.current = last.confirmed_state();
                let pending = matches!(last.state.as_deref(), None | Some("ACCEPTED_PENDING"));
                row.expiry_pending = pending && last.intent == "EXPIRE";
                row.expiry_blocked = last.expiry_blocked && !pending;
                row.actions = available(last.actions());
                row.state = last.request_state();
                row.version = last.position;
                row.operation = Some(last.operation_id);
                row.current_received_at = last.confirmed_received_at;
                row.effective_until = utc(last.confirmed_until_ms);
                row.received_at = last.received_at;
                if matches!(row.state, StateLabel::Refused) {
                    row.result_code = last.result_code;
                }
            }
            restrictions.push(row);
        }
        Ok(restrictions)
    }

    async fn submit(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        target: &Target,
        input: Decision,
    ) -> Result<(), BrowserError> {
        use oteryn_admin::audit::{self, AuditContext, Entry};
        use serde_json::json;

        let profile = input.profile.into();
        if !self.profiles.enabled(profile) {
            return Err(BrowserError::Unavailable);
        }
        // The shared issuance path takes N009 before the command counter.
        sqlx::query(
            "SELECT position FROM support_sanction_export_counter WHERE singleton FOR UPDATE",
        )
        .fetch_one(&mut **tx)
        .await?;
        lock_publication(tx).await?;
        let intent: Intent = input.action.into();
        let details = json!({
            "operation_id": input.operation,
            "character_id": target.character,
            "profile": input.profile.name(),
            "intent": intent.as_str(),
            "reason_code": input.reason.code(),
            "duration_minutes": input.minutes,
            "form_version": input.version,
        });
        // An identical retry reuses its committed decision. The audit Ref is
        // the opaque link between the private staff decision and its wire item.
        let replay: Option<bool> = sqlx::query_scalar(
            "SELECT COALESCE(a.actor=$2 AND c.account_id=$3 AND
                 a.after @> $4::jsonb,false)
             FROM support_enforcement_commands c
             LEFT JOIN audit_log a ON a.request_id=c.operation_id AND a.action='game.enforcement.requested'
             WHERE c.operation_id=$1",
        ).bind(input.operation).bind(input.actor).bind(target.account).bind(&details)
            .fetch_optional(&mut **tx).await?;
        if let Some(replay) = replay {
            return if replay {
                Ok(())
            } else {
                Err(BrowserError::Conflict)
            };
        }
        // Only a new restriction takes the configured policy revision.
        if intent == Intent::Apply && self.policy_revision.is_none() {
            return Err(BrowserError::Unavailable);
        }

        let previous = latest(tx, target.account, target.character, input.profile).await?;
        let actions = previous
            .as_ref()
            .map_or(&[Action::Apply][..], Latest::actions);
        if previous.as_ref().map_or(0, |row| row.position) != input.version
            || !actions.contains(&input.action)
        {
            return Err(BrowserError::Conflict);
        }
        let (stream, prior) = match (intent, &previous) {
            (Intent::Apply, _) => (Uuid::now_v7(), None),
            (_, Some(last)) => (last.sanction_stream_id, last.accepted_revision),
            _ => return Err(BrowserError::Conflict),
        };
        let (revision, expires, legacy_command) = if let Some(typed_revision) = previous
            .as_ref()
            .and_then(|last| last.typed_revision)
            .filter(|_| intent != Intent::Apply)
        {
            let (revision, expires) = super::Service::correct_from_console(
                tx,
                self.profiles,
                target,
                &input,
                super::EnforcementVersion {
                    sanction_stream_id: stream,
                    revision: typed_revision,
                },
                prior.ok_or(BrowserError::Conflict)?,
            )
            .await
            .map_err(|error| match error {
                super::Error::Conflict | super::Error::NotFound => BrowserError::Conflict,
                super::Error::InvalidInput => BrowserError::BadInput,
                _ => BrowserError::Unavailable,
            })?;
            (revision, expires, None)
        } else {
            // A correction keeps the policy of the decision Game accepted.
            let policy_revision = match (intent, prior) {
                (Intent::Apply, _) => self.policy_revision.ok_or(BrowserError::Unavailable)?,
                (_, Some(revision)) => decision_policy(tx, stream, revision).await?,
                (_, None) => return Err(BrowserError::Conflict),
            };
            let now_ms = database_now(tx).await?;
            let expires = input
                .minutes
                .map(|minutes| now_ms + i64::from(minutes) * 60_000);
            let mut command = Command {
                operation_id: input.operation,
                sanction_stream_id: stream,
                intent,
                profile,
                decision_revision: 1,
                prior_decision_revision: prior,
                policy_revision,
                account_id: target.account,
                character_id: target.character,
                effective_at_ms: expires.map(|_| now_ms),
                expires_at_ms: expires,
                reason_code: Some(input.reason.code()),
                decided_at_ms: now_ms,
                audit_ref: Uuid::nil(), // Set by the audit writer before publication.
                correlation_id: input.operation,
            };
            command.decision_revision =
                persist_platform_sanction(tx, &command, input.actor, None).await?;
            (command.decision_revision, expires, Some(command))
        };
        let target_id = stream.to_string();
        let mut after = details;
        after["decision_revision"] = json!(revision);
        after["sanction_stream_id"] = json!(stream);
        after["state"] = json!("pending");
        after["effective_until_ms"] = json!(expires);
        let audit_ref = audit::append(
            tx,
            Entry {
                context: AuditContext {
                    actor: Some(input.actor),
                    request_id: input.operation,
                },
                action: "game.enforcement.requested",
                target: &target_id,
                before: previous.as_ref().map_or(serde_json::Value::Null, |last| {
                    json!({
                        "sanction_stream_id": last.sanction_stream_id,
                        "decision_revision": last.decision_revision,
                        "receipt_state": last.state,
                        "effective_until_ms": last.effective_until_ms,
                    })
                }),
                after,
            },
        )
        .await?;
        let Some(mut command) = legacy_command else {
            return Ok(());
        };
        command.audit_ref = audit_ref;
        persist_typed_decision(tx, &command).await?;
        match record(tx, &self.profiles, &command).await {
            Ok(Some(_)) => Ok(()),
            Err(Error::Conflict | Error::Stale) => Err(BrowserError::Conflict),
            _ => Err(BrowserError::Unavailable),
        }
    }
}

/// Read the policy of the decision Game accepted, even if a newer
/// operation was refused or the stream head is an expiry attempt.
pub(super) async fn decision_policy(
    tx: &mut Transaction<'_, Postgres>,
    stream: Uuid,
    revision: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (convert_from(command,'UTF8')::jsonb->>'policy_revision')::bigint
         FROM support_enforcement_commands
         WHERE sanction_stream_id=$1 AND decision_revision=$2 AND intent IN ('APPLY','REPLACE')
         ORDER BY position DESC LIMIT 1",
    )
    .bind(stream)
    .bind(revision)
    .fetch_one(&mut **tx)
    .await
}

pub(super) async fn lock_publication(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1 FROM support_enforcement_counter WHERE singleton FOR UPDATE")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn database_now(tx: &mut Transaction<'_, Postgres>) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
        .fetch_one(&mut **tx)
        .await
}

pub(super) fn public_reason(code: u16, locale: &str) -> &'static str {
    let english = locale != "pl";
    match (code, english) {
        (7, false) => "Zakłócanie gry",
        (7, true) => "Disruptive behavior",
        (_, false) => "Naruszenie zasad",
        (_, true) => "Rule violation",
    }
}

/// The legacy-facing sanction and appeal use the same stable identity as N009
/// and the command. The typed history retains every moderator decision.
async fn persist_platform_sanction(
    tx: &mut Transaction<'_, Postgres>,
    command: &Command,
    actor: Uuid,
    staff_text: Option<(&str, &str)>,
) -> Result<i64, BrowserError> {
    let code = command.reason_code.ok_or(BrowserError::BadInput)?;
    let locale: String = sqlx::query_scalar("SELECT locale FROM accounts WHERE id=$1")
        .bind(command.account_id)
        .fetch_one(&mut **tx)
        .await?;
    let reason = staff_text.map_or_else(|| public_reason(code, &locale), |(reason, _)| reason);
    let (starts, ends) = if command.intent == Intent::Apply {
        sqlx::query("INSERT INTO sanctions(id,account_id,category,status,public_reason,
                        effective_at,expires_at,created_by,enforcement_profile,enforcement_character_id,moderator_notes)
                     VALUES($1,$2,'restriction','active',$3,to_timestamp($4::bigint::float8/1000),
                        to_timestamp($5::bigint::float8/1000),$6,$7,$8,$9)")
            .bind(command.sanction_stream_id).bind(command.account_id).bind(reason)
            .bind(command.effective_at_ms).bind(command.expires_at_ms).bind(actor)
            .bind(command.profile.as_str()).bind(command.character_id)
            .bind(staff_text.map(|(_, notes)| notes).filter(|notes| !notes.is_empty()))
            .execute(&mut **tx).await?;
        crate::appeals::Appeals { enabled: true }
            .register(tx, command.sanction_stream_id, command.account_id)
            .await
            .map_err(|_| BrowserError::Unavailable)?;
        (command.effective_at_ms, command.expires_at_ms)
    } else {
        let revoke = command.intent == Intent::Revoke;
        sqlx::query_as(
            "UPDATE sanctions
             SET status=CASE WHEN $7 THEN 'revoked' ELSE 'active' END,
                 public_reason=$4, effective_at=COALESCE(to_timestamp($5::bigint::float8/1000),effective_at),
                 expires_at=COALESCE(to_timestamp($6::bigint::float8/1000),expires_at),
                 lock_version=lock_version+1,updated_at=clock_timestamp()
             WHERE id=$1 AND account_id=$2 AND enforcement_profile=$3 AND enforcement_character_id=$8
               AND ($7 OR status='active')
             RETURNING (extract(epoch FROM effective_at)*1000)::bigint,
                       (extract(epoch FROM expires_at)*1000)::bigint",
        ).bind(command.sanction_stream_id).bind(command.account_id).bind(command.profile.as_str())
            .bind(reason).bind(command.effective_at_ms).bind(command.expires_at_ms)
            .bind(revoke).bind(command.character_id)
            .fetch_optional(&mut **tx).await?.ok_or(BrowserError::Conflict)?
    };

    let kind: i16 = match command.profile {
        Profile::Mute => 1,
        Profile::Jail => 2,
    };
    sqlx::query("SELECT support_sanction_export_append($1,$2,$3,$4,$5,$6,$7,$8,$9)")
        .bind(command.sanction_stream_id)
        .bind(command.account_id)
        .bind(command.character_id)
        .bind(kind)
        .bind(i32::from(code))
        .bind(reason)
        .bind(starts)
        .bind(ends)
        .bind(command.intent == Intent::Revoke)
        .execute(&mut **tx)
        .await?;
    export_revision(tx, command.sanction_stream_id)
        .await
        .map_err(Into::into)
}

async fn export_revision(
    tx: &mut Transaction<'_, Postgres>,
    stream: Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT decision_revision FROM support_sanction_export_revisions
         WHERE sanction_stream_id=$1 ORDER BY decision_revision DESC LIMIT 1",
    )
    .bind(stream)
    .fetch_one(&mut **tx)
    .await
}

pub(super) async fn persist_typed_decision(
    tx: &mut Transaction<'_, Postgres>,
    command: &Command,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO support_character_enforcement_decisions(sanction_id,decision_revision,operation_id,
            profile,character_id,intent,reason_code,decided_at_ms,expires_at_ms,reconcile_at_ms)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9::bigint,CASE WHEN $6='APPLY' THEN $9::bigint END)",
    )
    .bind(command.sanction_stream_id)
    .bind(command.decision_revision)
    .bind(command.operation_id)
    .bind(command.profile.as_str())
    .bind(command.character_id)
    .bind(command.intent.as_str())
    .bind(command.reason_code.map(i32::from))
    .bind(command.decided_at_ms)
    .bind(command.expires_at_ms)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct DueExpiry {
    sanction_id: Uuid,
    decision_revision: i64,
    policy_revision: i64,
    profile: String,
    account_id: Uuid,
    character_id: Uuid,
    operation_id: Uuid,
    head_operation: Uuid,
    head_revision: i64,
    head_state: Option<String>,
}

#[derive(sqlx::FromRow)]
struct RefusedExpiry {
    position: i64,
    operation_id: Uuid,
    sanction_stream_id: Uuid,
    decision_revision: i64,
    profile: String,
    account_id: Uuid,
    character_id: Uuid,
    policy_revision: i64,
}

#[derive(Debug)]
pub struct Expiry {
    pool: PgPool,
    profiles: Profiles,
    cursor: tokio::sync::Mutex<Option<(i64, Uuid)>>,
}
impl Expiry {
    pub fn new(pool: PgPool, profiles: Profiles) -> Self {
        Self {
            pool,
            profiles,
            cursor: tokio::sync::Mutex::new(None),
        }
    }

    async fn reconcile(&self) -> Result<(), Error> {
        if self.profiles == Profiles::default() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        if !lock_expiry_publication(&mut tx).await? {
            return Ok(());
        }
        let now = database_now(&mut tx).await?;
        // Walk a bounded page of raw timers before contending for publication.
        // Pending successors cannot starve later timers: the next pass resumes
        // after this page, wrapping at the end of the ordered due index.
        const PAGE_SIZE: i64 = 8;
        let page = {
            let mut cursor = self.cursor.lock().await;
            let (after_time, after_stream) = cursor.unwrap_or((0, Uuid::nil()));
            let page = sqlx::query_as::<_, (Uuid, i64, i64)>(
                "SELECT sanction_id,decision_revision,reconcile_at_ms
                 FROM support_character_enforcement_decisions
                 WHERE (reconcile_at_ms,sanction_id)>($1,$2) AND reconcile_at_ms<=$3
                 ORDER BY reconcile_at_ms,sanction_id LIMIT $4",
            )
            .bind(after_time)
            .bind(after_stream)
            .bind(now)
            .bind(PAGE_SIZE)
            .fetch_all(&mut *tx)
            .await?;
            *cursor = page
                .last()
                .filter(|_| page.len() as i64 == PAGE_SIZE)
                .map(|&(stream, _, time)| (time, stream));
            page
        };
        let expired_positions: Vec<_> = self
            .refused_expiries(&mut tx, None, now, PAGE_SIZE)
            .await?
            .into_iter()
            .map(|expiry| expiry.position)
            .collect();
        if page.is_empty() && expired_positions.is_empty() {
            return Ok(());
        }

        let locked: Option<bool> = sqlx::query_scalar(
            "SELECT singleton FROM support_enforcement_counter WHERE singleton FOR UPDATE SKIP LOCKED",
        ).fetch_optional(&mut *tx).await?;
        if locked.is_none() {
            return Ok(());
        }
        // Recheck the selected timer and its journal head after acquiring the
        // fence. The join can only inspect the page's explicit decision keys.
        // An initial APPLY can be reconciled without a terminal receipt while
        // it is still the head. Successor decisions retain their receipt checks.
        let (streams, revisions): (Vec<_>, Vec<_>) = page
            .into_iter()
            .map(|(stream, revision, _)| (stream, revision))
            .unzip();
        let due = sqlx::query_as::<_, DueExpiry>(
            "SELECT d.sanction_id,d.decision_revision,d.profile,c.account_id,d.character_id,
                    (convert_from(c.command, 'UTF8')::jsonb->>'policy_revision')::bigint AS policy_revision,
                    c.operation_id,head.operation_id AS head_operation,head.decision_revision AS head_revision,
                    terminal.state AS head_state
             FROM unnest($1::uuid[], $2::bigint[]) AS page(sanction_id,decision_revision)
             JOIN support_character_enforcement_decisions d USING(sanction_id,decision_revision)
             JOIN support_enforcement_commands c ON c.operation_id=d.operation_id
             LEFT JOIN support_enforcement_current_results confirmed
               ON confirmed.operation_id=c.operation_id
               AND confirmed.terminal AND confirmed.state IN ('APPLIED','REPLACED')
             JOIN LATERAL (
                 SELECT operation_id,decision_revision
                 FROM support_enforcement_commands WHERE sanction_stream_id=d.sanction_id
                 ORDER BY decision_revision DESC,position DESC LIMIT 1
             ) head ON true
             LEFT JOIN support_enforcement_current_results terminal
               ON terminal.operation_id=head.operation_id AND terminal.terminal
             WHERE d.reconcile_at_ms<=$3
               AND ((d.profile='MUTE' AND $4) OR (d.profile='JAIL' AND $5))
               AND ((confirmed.operation_id IS NOT NULL AND terminal.operation_id IS NOT NULL)
                 OR (c.intent='APPLY' AND head.operation_id=c.operation_id AND terminal.operation_id IS NULL))
             ORDER BY d.reconcile_at_ms,d.sanction_id",
        ).bind(streams).bind(revisions).bind(now).bind(self.profiles.enabled(Profile::Mute))
            .bind(self.profiles.enabled(Profile::Jail)).fetch_all(&mut *tx).await?;
        for item in due {
            sqlx::query(
                "UPDATE support_character_enforcement_decisions SET reconcile_at_ms=NULL,expiry_blocked_by=$3
                 WHERE sanction_id=$1 AND decision_revision=$2",
            )
            .bind(item.sanction_id)
            .bind(item.decision_revision)
            .bind(
                (item.head_operation != item.operation_id && item.head_state.as_deref() == Some("REJECTED"))
                    .then_some(item.head_operation),
            )
            .execute(&mut *tx)
            .await?;
            let stream = item.sanction_id;
            let revision = item.decision_revision;
            if item.head_operation != item.operation_id {
                if item.head_state.as_deref() == Some("REJECTED") {
                    tracing::warn!(target: "support.enforcement_expiry_revision_blocked",
                        %stream, revision, head_revision = item.head_revision,
                        "Game expiry of the prior decision is unconfirmed after a newer refusal");
                }
                continue;
            }
            let profile = Profile::parse(&item.profile).ok_or(Error::Encoding)?;
            let operation = Uuid::now_v7();
            let audit_ref = oteryn_admin::audit::append(
                &mut tx,
                oteryn_admin::audit::Entry {
                    context: oteryn_admin::audit::AuditContext {
                        actor: None,
                        request_id: operation,
                    },
                    action: "game.enforcement.expiry_requested",
                    target: &stream.to_string(),
                    before: serde_json::json!({"decision_revision":revision}),
                    after: serde_json::json!({"operation_id":operation,"state":"pending"}),
                },
            )
            .await
            .map_err(|_| Error::Encoding)?;
            let command = Command {
                operation_id: operation,
                sanction_stream_id: stream,
                intent: Intent::Expire,
                profile,
                decision_revision: revision,
                prior_decision_revision: None,
                policy_revision: item.policy_revision,
                account_id: item.account_id,
                character_id: item.character_id,
                effective_at_ms: None,
                expires_at_ms: None,
                reason_code: None,
                decided_at_ms: now,
                audit_ref,
                correlation_id: operation,
            };
            record(&mut tx, &self.profiles, &command)
                .await?
                .ok_or(Error::Stale)?;
        }
        if !expired_positions.is_empty() {
            self.recover_wrong_policy(&mut tx, &expired_positions, now)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    // Older workers could publish an expiry using a different policy from the
    // timed decision. Both receipts must still be current before retrying it.
    async fn refused_expiries(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        positions: Option<&[i64]>,
        now: i64,
        limit: i64,
    ) -> Result<Vec<RefusedExpiry>, Error> {
        Ok(sqlx::query_as(
            "SELECT failed.position,failed.operation_id,failed.sanction_stream_id,failed.decision_revision,
                    failed.profile,failed.account_id,failed.character_id,original.policy_revision
             FROM support_enforcement_commands failed
             JOIN support_enforcement_current_results refusal
               ON refusal.operation_id=failed.operation_id AND refusal.terminal AND refusal.state='REJECTED'
             JOIN LATERAL (
                 SELECT (convert_from(c.command,'UTF8')::jsonb->>'policy_revision')::bigint AS policy_revision,
                        (convert_from(c.command,'UTF8')::jsonb->>'expires_at_ms')::bigint AS expires_at_ms
                 FROM support_enforcement_commands c
                 JOIN support_enforcement_current_results confirmed ON confirmed.operation_id=c.operation_id
                 WHERE c.sanction_stream_id=failed.sanction_stream_id
                   AND c.decision_revision=failed.decision_revision AND c.position<failed.position
                   AND c.intent IN ('APPLY','REPLACE')
                   AND confirmed.terminal AND confirmed.state IN ('APPLIED','REPLACED')
                 ORDER BY c.position DESC LIMIT 1
             ) original ON true
             WHERE ($1::bigint[] IS NULL OR failed.position=ANY($1))
               AND failed.intent='EXPIRE' AND original.expires_at_ms<=$2
               AND ((failed.profile='MUTE' AND $3) OR (failed.profile='JAIL' AND $4))
               AND convert_from(refusal.result,'UTF8')::jsonb @> jsonb_build_object(
                   'result_code','CAPABILITY_CONFLICT','stream_state','ACTIVE',
                   'accepted_decision_revision',failed.decision_revision
               )
               AND (convert_from(failed.command,'UTF8')::jsonb->>'policy_revision')::bigint
                    <>original.policy_revision
               AND NOT EXISTS (
                 SELECT 1 FROM support_enforcement_commands newer
                 WHERE newer.sanction_stream_id=failed.sanction_stream_id
                   AND (newer.decision_revision,newer.position)>(failed.decision_revision,failed.position)
               )
             ORDER BY failed.position LIMIT $5",
        )
        .bind(positions)
        .bind(now)
        .bind(self.profiles.enabled(Profile::Mute))
        .bind(self.profiles.enabled(Profile::Jail))
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?)
    }

    async fn recover_wrong_policy(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        positions: &[i64],
        now: i64,
    ) -> Result<(), Error> {
        let candidates = self
            .refused_expiries(tx, Some(positions), now, positions.len() as i64)
            .await?;
        for item in candidates {
            let profile = Profile::parse(&item.profile).ok_or(Error::Encoding)?;
            let operation_id = Uuid::now_v7();
            let audit_ref = oteryn_admin::audit::append(
                tx,
                oteryn_admin::audit::Entry {
                    context: oteryn_admin::audit::AuditContext { actor: None, request_id: operation_id },
                    action: "game.enforcement.expiry_reconciled",
                    target: &item.sanction_stream_id.to_string(),
                    before: serde_json::json!({"refused_operation_id": item.operation_id}),
                    after: serde_json::json!({"operation_id": operation_id, "policy_revision": item.policy_revision}),
                },
            ).await.map_err(|_| Error::Encoding)?;
            let command = Command {
                operation_id,
                sanction_stream_id: item.sanction_stream_id,
                intent: Intent::Expire,
                profile,
                decision_revision: item.decision_revision,
                prior_decision_revision: None,
                policy_revision: item.policy_revision,
                account_id: item.account_id,
                character_id: item.character_id,
                effective_at_ms: None,
                expires_at_ms: None,
                reason_code: None,
                decided_at_ms: now,
                audit_ref,
                correlation_id: operation_id,
            };
            record_after(tx, &self.profiles, &command, Some(item.operation_id))
                .await?
                .ok_or(Error::Stale)?;
            sqlx::query(
                "UPDATE support_character_enforcement_decisions
                 SET reconcile_at_ms=NULL,expiry_blocked_by=NULL
                 WHERE sanction_id=$1 AND decision_revision=$2",
            )
            .bind(item.sanction_stream_id)
            .bind(item.decision_revision)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }
}

impl oteryn_db::outbox::Cleanup for Expiry {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move { self.reconcile().await.map_err(|error| error.to_string()) })
    }
}

/// Checks for overdue receipts even when an individual enforcement profile
/// has since been turned off.
#[derive(Debug)]
pub struct Overdue(pub PgPool);

impl Overdue {
    async fn check(&self) -> Result<Vec<Uuid>, Error> {
        let alarms = crate::enforcement_overdue::Scan::new(self.0.clone())
            .overdue()
            .await?;
        for operation in &alarms {
            tracing::warn!(target: "support.enforcement_result_overdue", %operation,
                "Enforcement command has no Game receipt after five minutes");
        }
        Ok(alarms)
    }
}

impl oteryn_db::outbox::Cleanup for Overdue {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move {
            self.check()
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    }
}

#[cfg(test)]
#[path = "enforcement_tests.rs"]
mod enforcement_tests;

#[cfg(test)]
#[path = "enforcement_correction_tests.rs"]
mod correction_tests;
