use super::{EXPORT_MINUTE_QUOTA, Error, ExportScope};
use crate::{
    audit::{self, AuditContext, Entry},
    rbac::{self, CheckContext, MutationCheck, Permission},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

const VERSION: &str = "oteryn-audit-evidence-v1";
const RETENTION_DAYS: i32 = 90;
const MAX_ENTRIES: i32 = 25_000;

#[derive(Deserialize, Serialize)]
struct Record {
    id: Uuid,
    actor: Option<Uuid>,
    actor_kind: String,
    action: String,
    target: String,
    before_digest: String,
    after_digest: String,
    request_id: Uuid,
    created_at: String,
    admin_operation_id: Option<Uuid>,
    correlation_id: Option<Uuid>,
    ip: Option<String>,
    row_digest: String,
}

impl Record {
    fn validate(&self) -> Result<(), Error> {
        if time::OffsetDateTime::parse(
            &self.created_at,
            &time::format_description::well_known::Rfc3339,
        )
        .is_err()
            || self.id.is_nil()
            || self.request_id.is_nil()
            || self.actor.is_some_and(|id| id.is_nil())
            || self.admin_operation_id.is_some_and(|id| id.is_nil())
            || self.correlation_id.is_some_and(|id| id.is_nil())
            || (self.admin_operation_id.is_some() && self.actor.is_none())
            || self.action.trim().is_empty()
            || self.target.trim().is_empty()
            || self
                .ip
                .as_ref()
                .is_some_and(|ip| ip.parse::<std::net::IpAddr>().is_err())
        {
            return Err(Error::Integrity);
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct Link<'a> {
    sequence: usize,
    previous_hash: String,
    hash: String,
    record: &'a Record,
}

#[derive(Serialize)]
struct Evidence<'a> {
    version: &'static str,
    day: &'a str,
    head: String,
    entries: Vec<Link<'a>>,
}

pub(super) async fn window(pool: &PgPool) -> Result<(String, String), sqlx::Error> {
    sqlx::query_as(
        "SELECT to_char(today - $1, 'YYYY-MM-DD'), to_char(today - 1, 'YYYY-MM-DD')
         FROM (SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date AS today) AS utc",
    )
    .bind(RETENTION_DAYS)
    .fetch_one(pool)
    .await
}

pub(super) async fn charge_export(pool: &PgPool, account: Uuid) -> Result<(), Error> {
    let (name, limit) = EXPORT_MINUTE_QUOTA;
    let (count, retry_after): (i64, i64) = sqlx::query_as(
        "INSERT INTO web_rate_limits (limiter_name, key_hash, window_start, count)
         VALUES ($3, sha256(uuid_send($1)), date_trunc('minute', statement_timestamp()), 1)
         ON CONFLICT (limiter_name, key_hash, window_start) DO UPDATE
         SET count = least(web_rate_limits.count + 1, $2 + 1)
         RETURNING count, greatest(1, ceil(extract(epoch FROM
             window_start + interval '1 minute' - statement_timestamp())))::bigint",
    )
    .bind(account)
    .bind(limit)
    .bind(name)
    .fetch_one(pool)
    .await?;
    if count > limit {
        return Err(Error::Limited(retry_after));
    }
    Ok(())
}

async fn check_window(connection: &mut PgConnection, day: &str) -> Result<(), Error> {
    let eligible: bool = sqlx::query_scalar(
        "SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date - $1::text::date BETWEEN 1 AND $2",
    )
    .bind(day)
    .bind(RETENTION_DAYS)
    .fetch_one(&mut *connection)
    .await?;
    if !eligible {
        return Err(Error::OutsideWindow);
    }
    Ok(())
}

async fn lock_day(connection: &mut PgConnection, day: &str) -> Result<(), Error> {
    check_window(connection, day).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(20261124, $1::text::date - DATE '2000-01-01')")
        .bind(day)
        .execute(&mut *connection)
        .await?;
    check_window(connection, day).await
}

async fn load(connection: &mut PgConnection, day: &str) -> Result<Vec<Record>, Error> {
    let count: i64 = sqlx::query_scalar(
        "SELECT greatest(
            (SELECT count(*) FROM (
                SELECT 1 FROM audit_log
                WHERE coalesce(evidence_day, (created_at AT TIME ZONE 'UTC')::date) = $1::text::date
                LIMIT $2
            ) AS entries),
            (SELECT count(*) FROM (
                SELECT 1 FROM audit_evidence_records WHERE day = $1::text::date LIMIT $2
            ) AS records)
        )",
    )
    .bind(day)
    .bind(MAX_ENTRIES + 1)
    .fetch_one(&mut *connection)
    .await?;
    if count > i64::from(MAX_ENTRIES) {
        return Err(Error::Limit);
    }
    let rows: Vec<(Option<sqlx::types::Json<Record>>, Option<bool>)> = sqlx::query_as(
        "WITH entries AS (
             SELECT entry FROM audit_log AS entry
             WHERE coalesce(evidence_day, (created_at AT TIME ZONE 'UTC')::date) = $1::text::date
         ), records AS (
             SELECT id, digest FROM audit_evidence_records WHERE day = $1::text::date
         )
         SELECT CASE WHEN (entry).id IS NOT NULL AND records.id IS NOT NULL THEN jsonb_build_object(
             'id', (entry).id, 'actor', (entry).actor,
             'actor_kind', CASE WHEN (entry).actor IS NULL THEN 'system' ELSE 'account' END,
             'action', (entry).action, 'target', (entry).target,
             'before_digest', encode(sha256(convert_to((entry).before::text, 'UTF8')), 'hex'),
             'after_digest', encode(sha256(convert_to((entry).after::text, 'UTF8')), 'hex'),
             'request_id', (entry).request_id, 'created_at', to_char(
                 (entry).created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
             'admin_operation_id', (entry).admin_operation_id,
             'correlation_id', (entry).correlation_id, 'ip', (entry).ip,
             'row_digest', encode(records.digest, 'hex')
         ) END, records.digest = audit_evidence_digest(entry)
         FROM entries FULL JOIN records ON (entry).id = records.id
         ORDER BY coalesce((entry).id, records.id)
         LIMIT $2",
    )
    .bind(day)
    .bind(MAX_ENTRIES + 1)
    .fetch_all(connection)
    .await?;
    if rows.len() > MAX_ENTRIES as usize {
        return Err(Error::Limit);
    }
    rows.into_iter()
        .map(|(record, valid)| {
            let (Some(record), Some(true)) = (record, valid) else {
                return Err(Error::Integrity);
            };
            record.0.validate()?;
            Ok(record.0)
        })
        .collect()
}

fn chain<'a>(
    day: &'a str,
    records: impl IntoIterator<Item = &'a Record>,
) -> Result<(Evidence<'a>, [u8; 32]), Error> {
    let mut digest: [u8; 32] = Sha256::digest(format!("{VERSION}\n{day}")).into();
    let mut entries = Vec::new();
    for record in records {
        let previous_hash = format!("{:x}", sha2::digest::Output::<Sha256>::from(digest));
        let mut hash = Sha256::new();
        hash.update(previous_hash.as_bytes());
        hash.update(b"\n");
        hash.update(serde_json_canonicalizer::to_vec(record)?);
        let next = hash.finalize();
        digest = next.into();
        entries.push(Link {
            sequence: entries.len() + 1,
            previous_hash,
            hash: format!("{next:x}"),
            record,
        });
    }
    Ok((
        Evidence {
            version: VERSION,
            day,
            head: format!("{:x}", sha2::digest::Output::<Sha256>::from(digest)),
            entries,
        },
        digest,
    ))
}

pub(super) async fn export(
    pool: &PgPool,
    authority: &dyn MutationCheck,
    actor: CheckContext,
    day: &str,
    scope: Option<ExportScope>,
) -> Result<Vec<u8>, Error> {
    let read_committed = sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED");
    let mut tx = pool.begin().await?;
    read_committed.execute(&mut *tx).await?;
    rbac::mutation_budget(&mut tx).await?;
    const PERMISSIONS: &[Permission] = &[Permission::Access, Permission::ViewAudit];
    let locked_day = day.to_owned();
    rbac::authorize_mutation_with_resources_domain(
        &mut tx,
        &[],
        |connection| Box::pin(async move { lock_day(connection, &locked_day).await }),
        authority,
        actor,
        PERMISSIONS,
    )
    .await?;
    let records = load(&mut tx, day).await?;
    let restricted = records
        .iter()
        .any(|record| record.action == audit::BINDING_ALARM_ACTION);
    let redact = if restricted {
        match authority
            .check(&mut tx, actor, audit::BINDING_ALARM_PERMISSION)
            .await
        {
            Ok(()) => false,
            Err(rbac::Error::Denied) if matches!(scope, Some(ExportScope::Visible)) => true,
            Err(error) => return Err(error.into()),
        }
    } else {
        false
    };
    let (evidence, digest) = chain(day, &records)?;
    let count = i32::try_from(evidence.entries.len()).map_err(|_| Error::Limit)?;
    let stored: Option<(Vec<u8>, i32)> = sqlx::query_as(
        "SELECT head, entry_count FROM audit_evidence_seals WHERE day = $1::text::date",
    )
    .bind(day)
    .fetch_optional(&mut *tx)
    .await?;
    match stored {
        Some((head, entry_count)) if head != digest || entry_count != count => {
            return Err(Error::Integrity);
        }
        Some(_) => {}
        None => {
            sqlx::query(
                "INSERT INTO audit_evidence_seals (day, head, entry_count)
                 VALUES ($1::text::date, $2, $3)",
            )
            .bind(day)
            .bind(digest.as_slice())
            .bind(count)
            .execute(&mut *tx)
            .await?;
        }
    }
    let visible = if redact {
        Some(
            chain(
                day,
                records
                    .iter()
                    .filter(|record| record.action != audit::BINDING_ALARM_ACTION),
            )?
            .0,
        )
    } else {
        None
    };
    let download = visible.as_ref().unwrap_or(&evidence);
    let request_id = Uuid::now_v7();
    audit::append(
        &mut tx,
        Entry {
            context: AuditContext {
                actor: Some(actor.account),
                request_id,
            },
            action: "audit.evidence.exported",
            target: day,
            before: serde_json::Value::Null,
            after: serde_json::json!({"head": download.head, "entry_count": download.entries.len()}),
        },
    )
    .await?;
    for permission in PERMISSIONS
        .iter()
        .copied()
        .chain((restricted && !redact).then_some(audit::BINDING_ALARM_PERMISSION))
    {
        authority.check(&mut tx, actor, permission).await?;
    }
    let body = serde_json::to_vec(download)?;
    tx.commit().await?;
    tracing::info!(
        target: "oteryn_admin::audit_anchor",
        version = VERSION, day, head = evidence.head, entry_count = count, %request_id,
        "Platform audit evidence anchor",
    );
    Ok(body)
}
