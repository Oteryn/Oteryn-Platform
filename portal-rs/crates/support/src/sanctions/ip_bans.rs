//! The IP ban command wire: routes A1 to A4 of
//! `docs/contracts/OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md` section 3.
//! The policy and its journal are written by `oteryn_admin::ip_bans`; this module
//! only serves that journal and stores what the game answers. Transport, statuses
//! and limits are those of the v1 wire in [`super::enforcement`], whose routes,
//! tables and positions stay separate.
//!
//! Mount only behind the verified TLS 1.3 / HTTP/1.1 internal listener.
use super::enforcement::{
    self, Budget, Error, TIMEOUT, admitted, answer, exact, integer, object, policy, probe, string,
    text, uuid7,
};
use axum::{
    Router,
    extract::{Request, State},
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use oteryn_admin::ip_bans::{
    FLAG,
    command::{Intent, digest},
};
use oteryn_internal_api::{
    canonical::{self, Shape, Value},
    guard::{self, IdentityMap, JsonRule},
};
use sqlx::{PgConnection, PgPool, Row};
use std::sync::Arc;
use uuid::Uuid;

pub const STREAM_PATH: &str = "/internal/v2/support/enforcement-commands/stream/read";
pub const COMMAND_PATH: &str = "/internal/v2/support/enforcement-commands/commands/read";
pub const RESULTS_PATH: &str = "/internal/v2/support/enforcement-commands/results";
pub const RECONCILE_PATH: &str = "/internal/v2/support/enforcement-commands/reconcile/read";
/// Reader group: A1, A2 and A4.
pub const READER_GROUP: &str = "support-ip-ban-reader";
/// Results group: A3.
pub const RESULTS_GROUP: &str = "support-ip-ban-results";
pub const READER_IDENTITY: &str = "OTERYN_IP_BANS_READER_IDENTITY";
pub const RESULTS_IDENTITY: &str = "OTERYN_IP_BANS_RESULTS_IDENTITY";
pub const CAPABILITY: &str = "oteryn.enforcement.ip-ban.v2";
const REQUESTS_PER_MINUTE: u32 = 1200;
const MAX_PAGE: usize = 262_144;
const MAX_RESULT: usize = 1024;
/// Largest page envelope: schema, next cursor, checkpoint and punctuation.
const ENVELOPE: usize = 384;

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

/// Whether the routes answer. The caller also requires valid internal identities.
pub fn enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup(FLAG).as_deref() == Some("true")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cursor {
    epoch: i64,
    position: i64,
}
impl Cursor {
    fn parse(raw: &str) -> Option<Self> {
        let positive = |part: &str| {
            part.parse::<i64>()
                .ok()
                .filter(|n| *n >= 1 && part == n.to_string())
        };
        let (epoch, position) = raw.strip_prefix("v2:")?.split_once(':')?;
        Some(Self {
            epoch: positive(epoch)?,
            position: positive(position)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Page {
    after: Option<Cursor>,
    limit: i64,
}
impl Page {
    fn decode(value: &Value, schema: &str) -> Result<Self, Error> {
        exact(value, &["schema", "after", "limit"])?;
        if string(value.get("schema"))? != schema {
            return Err(Error::Invalid);
        }
        let after = match value.get("after") {
            Some(Value::Null) => None,
            after => Some(Cursor::parse(string(after)?).ok_or(Error::Invalid)?),
        };
        Ok(Self {
            after,
            limit: integer(value.get("limit"), 1, 500)?,
        })
    }

    /// The last position already read; a cursor of another epoch, or beyond the
    /// journal, is refused.
    fn position(self, head: &Checkpoint) -> Result<i64, Error> {
        match self.after {
            None => Ok(0),
            Some(after) if after.epoch == head.epoch && after.position <= head.position => {
                Ok(after.position)
            }
            Some(_) => Err(Error::Invalid),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Checkpoint {
    epoch: i64,
    position: i64,
    complete_through_ms: i64,
}

/// Holding the counter keeps every writer out until the caller commits. A writer
/// reads its decision time after it takes the counter, so nothing decided at or
/// before `complete_through_ms` is missing from the journal.
async fn checkpoint(tx: &mut PgConnection) -> Result<Checkpoint, Error> {
    let (epoch, position): (i64, i64) = sqlx::query_as(
        "SELECT stream_epoch,position FROM ip_ban_counter WHERE singleton FOR SHARE",
    )
    .fetch_one(&mut *tx)
    .await?;
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(tx)
            .await?;
    Ok(Checkpoint {
        epoch,
        position,
        // The millisecond in progress may still receive a decision.
        complete_through_ms: now - 1,
    })
}

/// Wrap canonical items, dropping any tail that would exceed the page limit.
fn encode_page(
    schema: &str,
    epoch: i64,
    items: Vec<(i64, Vec<u8>)>,
    checkpoint: Option<&Checkpoint>,
) -> Result<Vec<u8>, Error> {
    let mut bytes = format!("{{\"schema\":\"{schema}\",\"items\":[").into_bytes();
    let mut last = None;
    for (position, item) in items {
        if bytes.len() + item.len() + ENVELOPE > MAX_PAGE {
            break;
        }
        if last.is_some() {
            bytes.push(b',');
        }
        bytes.extend_from_slice(&item);
        last = Some(position);
    }
    let cursor = last.map_or("null".into(), |n| format!("\"v2:{epoch}:{n}\""));
    bytes.extend_from_slice(format!("],\"next_cursor\":{cursor}").as_bytes());
    if let Some(head) = checkpoint {
        bytes.extend_from_slice(
            format!(
                ",\"checkpoint\":{{\"stream_epoch\":{},\"through_position\":{},\"complete_through_ms\":{}}}",
                head.epoch, head.position, head.complete_through_ms
            )
            .as_bytes(),
        );
    }
    bytes.push(b'}');
    if bytes.len() > MAX_PAGE {
        return Err(Error::Encoding);
    }
    Ok(bytes)
}

/// A1: commands in publication order, with the checkpoint they are complete to.
async fn read_stream(pool: &PgPool, page: Page) -> Result<Vec<u8>, Error> {
    let mut tx = pool.begin().await?;
    let head = checkpoint(&mut tx).await?;
    let items: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT position,command FROM ip_ban_commands WHERE position>$1 ORDER BY position LIMIT $2",
    )
    .bind(page.position(&head)?)
    .bind(page.limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    encode_page(
        "oteryn.enforcement_command_stream_page.v2",
        head.epoch,
        items,
        Some(&head),
    )
}

/// A2: one command's stored bytes, verbatim.
async fn read_command(pool: &PgPool, operation_id: Uuid) -> Result<Vec<u8>, Error> {
    sqlx::query_scalar("SELECT command FROM ip_ban_commands WHERE operation_id=$1")
        .bind(operation_id)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::NotFound)
}

/// A4: the current result of every operation, in publication order.
async fn read_reconcile(pool: &PgPool, page: Page) -> Result<Vec<u8>, Error> {
    let mut tx = pool.begin().await?;
    let head = checkpoint(&mut tx).await?;
    let rows = sqlx::query(
        "SELECT c.position,c.operation_id,c.sanction_stream_id,
                r.state,r.receipt_revision,r.result_digest,r.recovery_generation
           FROM ip_ban_commands c
           LEFT JOIN LATERAL (
                SELECT state,receipt_revision,result_digest,recovery_generation
                  FROM ip_ban_current_results WHERE operation_id=c.operation_id
           ) r ON true
          WHERE c.position>$1 ORDER BY c.position LIMIT $2",
    )
    .bind(page.position(&head)?)
    .bind(page.limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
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
            (
                "recovery_generation",
                row.try_get::<Option<i64>, _>("recovery_generation")?
                    .map_or(Value::Null, Value::Signed),
            ),
        ]);
        items.push((
            row.try_get("position")?,
            canonical::encode(&item).map_err(|_| Error::Encoding)?,
        ));
    }
    encode_page(
        "oteryn.enforcement_reconcile_page.v2",
        head.epoch,
        items,
        None,
    )
}

/// One decoded A3 body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Receipt {
    operation_id: Uuid,
    sanction_stream_id: Uuid,
    command_digest: String,
    receipt_revision: i32,
    recovery_generation: i64,
    facts: Facts,
}

/// What a result says, without the generation and time a re-attestation renews.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct Facts {
    state: String,
    result_code: String,
    accepted_decision_revision: i64,
    stream_state: String,
    effective_until_ms: Option<i64>,
}

impl Receipt {
    /// Every rule that needs only the body.
    fn decode(value: &Value) -> Result<Self, Error> {
        RESULT_SHAPE.validate(value).map_err(|_| Error::Invalid)?;
        let command_digest = string(value.get("command_digest"))?;
        let lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        if string(value.get("schema"))? != "oteryn.enforcement_result.v2"
            || string(value.get("capability_revision"))? != CAPABILITY
            || command_digest.len() != 64
            || !command_digest.bytes().all(lower_hex)
        {
            return Err(Error::Invalid);
        }
        let facts = Facts {
            state: string(value.get("state"))?.into(),
            result_code: string(value.get("result_code"))?.into(),
            accepted_decision_revision: integer(
                value.get("accepted_decision_revision"),
                0,
                i64::MAX,
            )?,
            stream_state: string(value.get("stream_state"))?.into(),
            effective_until_ms: match value.get("effective_until_ms") {
                Some(Value::Null) => None,
                until => Some(integer(until, 1, i64::MAX)?),
            },
        };
        let effect = match facts.state.as_str() {
            "APPLIED" | "REPLACED" => "ON_NEXT_ADMISSION",
            _ => "NONE",
        };
        if !facts.consistent() || string(value.get("runtime_effect"))? != effect {
            return Err(Error::Invalid);
        }
        integer(value.get("decided_at_ms"), 1, i64::MAX)?;
        Ok(Self {
            operation_id: uuid7(value.get("operation_id"))?,
            sanction_stream_id: uuid7(value.get("sanction_stream_id"))?,
            command_digest: command_digest.into(),
            receipt_revision: i32::try_from(integer(value.get("receipt_revision"), 1, 65535)?)
                .map_err(|_| Error::Invalid)?,
            recovery_generation: integer(value.get("recovery_generation"), 1, i64::MAX)?,
            facts,
        })
    }
}

impl Facts {
    fn terminal(&self) -> bool {
        self.state != "ACCEPTED_PENDING"
    }

    fn consistent(&self) -> bool {
        let code = self.result_code.as_str();
        let code_allowed = match self.state.as_str() {
            "ACCEPTED_PENDING" => code == "PENDING_EXPIRY",
            "APPLIED" | "REPLACED" | "REVOKED" | "EXPIRED" => code == "OK",
            "REJECTED" => matches!(
                code,
                "UNSUPPORTED"
                    | "STALE_REVISION"
                    | "OPERATION_CONFLICT"
                    | "CAPABILITY_CONFLICT"
                    | "INTERNAL_NON_RETRYABLE"
            ),
            _ => false,
        };
        let stream_allowed = match self.stream_state.as_str() {
            "NONE" => self.accepted_decision_revision == 0 && self.effective_until_ms.is_none(),
            "REVOKED" | "EXPIRED" => {
                self.accepted_decision_revision > 0 && self.effective_until_ms.is_none()
            }
            "PENDING" | "ACTIVE" => {
                self.accepted_decision_revision > 0 && self.effective_until_ms.is_some()
            }
            _ => false,
        };
        code_allowed && stream_allowed
    }

    /// Whether these facts can answer a command of this intent and revision.
    fn answers(&self, intent: Intent, decision_revision: i64) -> bool {
        let (expected, stream_state) = match self.state.as_str() {
            "ACCEPTED_PENDING" => {
                return intent == Intent::Expire
                    && self.accepted_decision_revision == decision_revision
                    && matches!(self.stream_state.as_str(), "PENDING" | "ACTIVE");
            }
            "APPLIED" => (Intent::Apply, "ACTIVE"),
            "REPLACED" => (Intent::Replace, "ACTIVE"),
            "REVOKED" => (Intent::Revoke, "REVOKED"),
            "EXPIRED" => (Intent::Expire, "EXPIRED"),
            _ => return true,
        };
        intent == expected
            && self.stream_state == stream_state
            && self.accepted_decision_revision == decision_revision
    }
}

/// A3, in one transaction. A byte-identical copy of a result that still speaks for
/// its operation writes nothing. Everything else is checked within the result's own
/// recovery generation, and a generation the game has lost is refused.
async fn ingest(pool: &PgPool, receipt: &Receipt, bytes: &[u8]) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    enforcement::lock_restore(&mut tx, false).await?;
    // Staff decisions read the last result under the same lock.
    sqlx::query("SELECT position FROM ip_ban_counter WHERE singleton FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    let (stream, intent, command_digest, decision_revision): (Uuid, String, String, i64) =
        sqlx::query_as(
            "SELECT sanction_stream_id,intent,command_digest,decision_revision
               FROM ip_ban_commands WHERE operation_id=$1",
        )
        .bind(receipt.operation_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?;
    let intent = Intent::parse(&intent).ok_or(Error::Encoding)?;
    if stream != receipt.sanction_stream_id || !receipt.facts.answers(intent, decision_revision) {
        return Err(Error::Invalid);
    }
    if command_digest != receipt.command_digest {
        return Err(Error::Conflict);
    }
    let current: Option<(i64, bool)> = sqlx::query_as(
        "SELECT recovery_generation,terminal FROM ip_ban_current_results WHERE operation_id=$1",
    )
    .bind(receipt.operation_id)
    .fetch_optional(&mut *tx)
    .await?;
    let stored: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT result FROM ip_ban_results
          WHERE operation_id=$1 AND recovery_generation=$2 AND receipt_revision=$3",
    )
    .bind(receipt.operation_id)
    .bind(receipt.recovery_generation)
    .bind(receipt.receipt_revision)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(stored) = stored {
        let speaks =
            current.is_some_and(|(generation, _)| generation == receipt.recovery_generation);
        return if speaks && stored == bytes {
            Ok(())
        } else {
            Err(Error::Conflict)
        };
    }
    let superseded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM support_enforcement_restore_events WHERE new_generation>$1)",
    )
    .bind(receipt.recovery_generation)
    .fetch_one(&mut *tx)
    .await?;
    if superseded || current.is_some_and(|(generation, _)| generation > receipt.recovery_generation)
    {
        return Err(Error::Conflict);
    }
    // One terminal result ends a generation and stays its highest revision.
    let blocked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ip_ban_results
          WHERE operation_id=$1 AND recovery_generation=$2
            AND ((terminal AND ($4 OR receipt_revision<$3)) OR ($4 AND receipt_revision>$3)))",
    )
    .bind(receipt.operation_id)
    .bind(receipt.recovery_generation)
    .bind(receipt.receipt_revision)
    .bind(receipt.facts.terminal())
    .fetch_one(&mut *tx)
    .await?;
    if blocked {
        return Err(Error::Conflict);
    }
    // A later generation may repeat a decision that survived the restore, not
    // change it.
    if let Some((generation, true)) = current
        && generation < receipt.recovery_generation
        && receipt.facts.terminal()
    {
        let settled: Facts = sqlx::query_as(
            "SELECT state,result_code,accepted_decision_revision,stream_state,effective_until_ms
               FROM ip_ban_current_results WHERE operation_id=$1",
        )
        .bind(receipt.operation_id)
        .fetch_one(&mut *tx)
        .await?;
        if settled != receipt.facts {
            return Err(Error::Conflict);
        }
    }
    sqlx::query(
        "INSERT INTO ip_ban_results
           (operation_id,recovery_generation,receipt_revision,state,result_code,
            accepted_decision_revision,stream_state,effective_until_ms,terminal,result,result_digest)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
    )
    .bind(receipt.operation_id)
    .bind(receipt.recovery_generation)
    .bind(receipt.receipt_revision)
    .bind(&receipt.facts.state)
    .bind(&receipt.facts.result_code)
    .bind(receipt.facts.accepted_decision_revision)
    .bind(&receipt.facts.stream_state)
    .bind(receipt.facts.effective_until_ms)
    .bind(receipt.facts.terminal())
    .bind(bytes)
    .bind(digest(bytes))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

struct Shared {
    pool: PgPool,
    reader: Budget,
    results: Budget,
    reader_probe: Router,
    results_probe: Router,
}

/// `identities` is the complete process map, so the two peers here are part of the
/// one overlap check with v1 and every other internal purpose.
pub fn router(pool: PgPool, enabled: bool, identities: Arc<IdentityMap>) -> Router {
    let shared = Arc::new(Shared {
        pool,
        reader: Budget::new(),
        results: Budget::new(),
        reader_probe: probe(&identities, enabled, READER_GROUP),
        results_probe: probe(&identities, enabled, RESULTS_GROUP),
    });
    let reader = guard::protect(
        Router::new()
            .route(STREAM_PATH, post(stream))
            .route(COMMAND_PATH, post(command))
            .route(RECONCILE_PATH, post(reconcile)),
        identities.clone(),
        policy(enabled, READER_GROUP, 256, JsonRule::Object),
    );
    let results = guard::protect(
        Router::new().route(RESULTS_PATH, post(result)),
        identities,
        policy(
            enabled,
            RESULTS_GROUP,
            MAX_RESULT,
            JsonRule::Canonical(&RESULT_SHAPE),
        ),
    );
    reader
        .merge(results)
        .with_state(shared.clone())
        .route_layer(middleware::from_fn_with_state(shared, peer))
        .layer(middleware::from_fn(enforcement::response_headers))
}

async fn peer(State(shared): State<Arc<Shared>>, request: Request, next: Next) -> Response {
    let (target, budget) = if request.uri().path() == RESULTS_PATH {
        (&shared.results_probe, &shared.results)
    } else {
        (&shared.reader_probe, &shared.reader)
    };
    admitted(target, budget, REQUESTS_PER_MINUTE, request, next).await
}

fn decoded<T>(
    request: &Request,
    decode: impl FnOnce(&Value) -> Result<T, Error>,
) -> Result<T, Error> {
    request
        .extensions()
        .get::<Value>()
        .ok_or(Error::Invalid)
        .and_then(decode)
}

async fn stream(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let page = decoded(&request, |value| {
        Page::decode(value, "oteryn.enforcement_command_stream_request.v2")
    });
    let read = async { read_stream(&shared.pool, page?).await };
    answer(tokio::time::timeout(TIMEOUT, read).await)
}

async fn reconcile(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let page = decoded(&request, |value| {
        Page::decode(value, "oteryn.enforcement_reconcile_request.v2")
    });
    let read = async { read_reconcile(&shared.pool, page?).await };
    answer(tokio::time::timeout(TIMEOUT, read).await)
}

async fn command(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let operation_id = decoded(&request, |value| {
        exact(value, &["schema", "operation_id"])?;
        if string(value.get("schema"))? != "oteryn.enforcement_command_read_request.v2" {
            return Err(Error::Invalid);
        }
        uuid7(value.get("operation_id"))
    });
    let read = async { read_command(&shared.pool, operation_id?).await };
    answer(tokio::time::timeout(TIMEOUT, read).await)
}

async fn result(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    // The guard admitted only canonical bytes, so re-encoding yields them exactly.
    let receipt = decoded(&request, |value| {
        Ok((
            Receipt::decode(value)?,
            canonical::encode(value).map_err(|_| Error::Invalid)?,
        ))
    });
    let write = async {
        let (receipt, bytes) = receipt?;
        ingest(&shared.pool, &receipt, &bytes).await?;
        Ok(br#"{"schema":"oteryn.enforcement_result_ack.v2","result":"accepted"}"#.to_vec())
    };
    answer(tokio::time::timeout(TIMEOUT, write).await)
}

#[cfg(test)]
mod tests;
