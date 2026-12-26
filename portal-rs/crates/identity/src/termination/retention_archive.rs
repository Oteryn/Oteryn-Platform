//! Scheduled removal of old personal data, with an encrypted copy stored first.
//!
//! Each source row is copied and removed in one transaction. Without a valid
//! key, or when the copy cannot be stored, the source row stays unchanged.
use super::game_closure::reconcile;
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use serde::Serialize;
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const ENABLED_ENV: &str = "OTERYN_RETENTION_ARCHIVE_ENABLED";
pub const KEY_ENV: &str = "OTERYN_RETENTION_ARCHIVE_KEY";
pub const JOB_KIND: &str = "identity.retention-archive";

/// How long a copy can be restored. A restore starts the period again.
pub const ARCHIVE_DAYS: i32 = 90;
/// The worker cancels a cleanup after 30 seconds.
const BUDGET: Duration = Duration::from_secs(20);
const BATCH: i64 = 100;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("retention archive key is missing or invalid")]
    Key,
    #[error("retention archive encryption failed")]
    Cipher,
    #[error("retention archive access refused")]
    Unauthorized,
    #[error("retention archive copy not found")]
    NotFound,
    #[error("the source record already exists")]
    SourceExists,
    #[error("the source record changed during archiving")]
    SourceChanged,
    #[error("retention archive database failure")]
    Database(#[from] sqlx::Error),
}
type Result<T> = std::result::Result<T, Error>;

/// Source table, source key, policy, nonce and encrypted payload of one copy.
type ArchivedCopy = (String, Uuid, String, Vec<u8>, Vec<u8>);

/// The key accepts the same format as the reset delivery key.
#[derive(Clone)]
pub struct ArchiveKey([u8; 32]);

impl std::fmt::Debug for ArchiveKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ArchiveKey([redacted])")
    }
}

impl ArchiveKey {
    pub fn parse(value: &str) -> Option<Self> {
        if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let mut key = [0; 32];
        for (index, byte) in key.iter_mut().enumerate() {
            *byte = u8::from_str_radix(value.get(index * 2..index * 2 + 2)?, 16).ok()?;
        }
        Some(Self(key))
    }

    fn cipher(&self) -> Result<Aes256Gcm> {
        Aes256Gcm::new_from_slice(&self.0).map_err(|_| Error::Cipher)
    }

    fn seal(&self, context: &str, plain: &[u8]) -> Result<([u8; 12], Vec<u8>)> {
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(|_| Error::Cipher)?;
        let payload = self
            .cipher()?
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plain,
                    aad: context.as_bytes(),
                },
            )
            .map_err(|_| Error::Cipher)?;
        Ok((nonce, payload))
    }

    fn open(&self, context: &str, nonce: &[u8], payload: &[u8]) -> Result<String> {
        let nonce = <[u8; 12]>::try_from(nonce).map_err(|_| Error::Cipher)?;
        let plain = self
            .cipher()?
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: payload,
                    aad: context.as_bytes(),
                },
            )
            .map_err(|_| Error::Cipher)?;
        String::from_utf8(plain).map_err(|_| Error::Cipher)
    }
}

/// Binds a payload to its source so copies cannot be exchanged.
fn context(policy: &str, table: &str, key: Uuid) -> String {
    format!("{policy}\n{table}\n{key}")
}

/// Static SQL fragments for one source table. `row` is its alias.
struct Source {
    policy: &'static str,
    table: &'static str,
    row: &'static str,
    from: &'static str,
    due: &'static str,
    accounts: &'static str,
    /// Remove the personal data of row $1.
    remove: &'static str,
    /// Put back the JSON row $1 only when its source is still removed.
    restore: &'static str,
}

/// Mail goes before its address change, which holds the needed-until time.
const SOURCES: &[Source] = &[
    Source {
        policy: "email-change-90-days",
        table: "account_email_change_mail",
        row: "m",
        from: "account_email_change_mail m JOIN account_email_changes c ON c.id=m.change_id",
        due: "coalesce(c.cancelled_at,c.reverted_at,
                  greatest(c.expires_at,c.revert_until,c.retry_until,c.recovery_retry_until))
              <= statement_timestamp()-interval '90 days'",
        accounts: "ARRAY[c.account_id]",
        remove: "DELETE FROM account_email_change_mail WHERE id=$1",
        restore: "INSERT INTO account_email_change_mail
                  SELECT p.* FROM jsonb_populate_record(NULL::account_email_change_mail,$1::jsonb) p
                  ON CONFLICT (id) DO NOTHING",
    },
    // Deleting a change would also release its wallet hold and its staff
    // submission key, so only the addresses are removed. The markers have no
    // "@" and can never match or reserve an address.
    Source {
        policy: "email-change-90-days",
        table: "account_email_changes",
        row: "c",
        from: "account_email_changes c",
        due: "c.old_email<>'removed-old'
              AND coalesce(c.cancelled_at,c.reverted_at,
                  greatest(c.expires_at,c.revert_until,c.retry_until,c.recovery_retry_until))
              <= statement_timestamp()-interval '90 days'
              AND NOT (c.kind='primary' AND c.applied_at IS NOT NULL AND EXISTS (
                  SELECT FROM referral_email_invitations i
                  WHERE lower(i.recipient) IN (lower(c.old_email),lower(c.new_email))))",
        accounts: "ARRAY[c.account_id]",
        remove: "UPDATE account_email_changes SET old_email='removed-old',new_email='removed-new',
                     previous_backup_email=NULL,previous_backup_verified_at=NULL
                 WHERE id=$1",
        restore: "UPDATE account_email_changes c SET old_email=p.old_email,new_email=p.new_email,
                      previous_backup_email=p.previous_backup_email,
                      previous_backup_verified_at=p.previous_backup_verified_at
                  FROM jsonb_populate_record(NULL::account_email_changes,$1::jsonb) p
                  WHERE c.id=p.id AND c.old_email='removed-old'",
    },
    // The report row stays because sanctions and reviews refer to it.
    Source {
        policy: "sanction-evidence-12-months",
        table: "player_reports",
        row: "r",
        from: "player_reports r",
        due: "(r.evidence_summary IS NOT NULL OR r.moderator_notes IS NOT NULL)
              AND r.status IN ('actioned','rejected','closed')
              AND r.processed_at <= statement_timestamp()-interval '12 months'
              AND (r.sanction_id IS NOT NULL OR r.enforcement_decision_id IS NOT NULL
                   OR r.registered_sanction_id IS NOT NULL
                   OR EXISTS (SELECT FROM admin_sanction_reviews v WHERE v.report_id=r.id))
              AND NOT EXISTS (SELECT FROM sanctions s WHERE s.id=r.sanction_id
                  AND (s.status='pending' OR (s.status='active'
                       AND (s.expires_at IS NULL OR s.expires_at>statement_timestamp()))))
              AND NOT EXISTS (SELECT FROM support_enforcement_decisions d
                  WHERE d.id=r.enforcement_decision_id AND NOT d.revoked
                    AND d.expires_at_ms>extract(epoch FROM statement_timestamp())*1000)
              AND NOT EXISTS (SELECT FROM support_sanction_export_revisions e
                  WHERE e.sanction_stream_id=r.registered_sanction_id AND NOT e.revoked
                    AND (e.ends_at_ms IS NULL
                         OR e.ends_at_ms>extract(epoch FROM statement_timestamp())*1000)
                    AND NOT EXISTS (SELECT FROM support_sanction_export_revisions n
                        WHERE n.sanction_stream_id=e.sanction_stream_id
                          AND n.decision_revision>e.decision_revision))
              AND NOT EXISTS (SELECT FROM admin_sanction_reviews v
                  WHERE v.report_id=r.id AND v.superseded_at IS NULL AND v.lift_approved_at IS NULL
                    AND (v.expires_at IS NULL OR v.expires_at>statement_timestamp()))
              AND NOT EXISTS (SELECT FROM support_appeal_workflows w
                  WHERE w.sanction_id IN (r.sanction_id,r.enforcement_decision_id,r.registered_sanction_id)
                    AND (w.status IN ('requested','reviewing')
                         OR (w.status IN ('accepted','rejected')
                             AND w.updated_at>statement_timestamp()-interval '12 months')))",
        accounts: "ARRAY(SELECT a.id FROM accounts a JOIN (
                  SELECT r.reporter_account_id
                  UNION SELECT r.verified_target_account_id
                  UNION SELECT s.account_id FROM sanctions s WHERE s.id=r.sanction_id
                  UNION SELECT d.account_id FROM support_enforcement_decisions d
                      WHERE d.id=r.enforcement_decision_id
                  UNION SELECT w.owner_id FROM support_appeal_workflows w
                      WHERE w.sanction_id=r.registered_sanction_id
                  UNION SELECT t.account_id FROM admin_sanction_reviews v
                      JOIN admin_sanction_review_targets t ON t.id=v.target_id
                      WHERE v.report_id=r.id
              ) x(id) ON a.id=x.id ORDER BY a.id)",
        remove: "UPDATE player_reports SET evidence_summary=NULL,moderator_notes=NULL WHERE id=$1",
        restore: "UPDATE player_reports r SET evidence_summary=p.evidence_summary,
                      moderator_notes=p.moderator_notes
                  FROM jsonb_populate_record(NULL::player_reports,$1::jsonb) p
                  WHERE r.id=p.id AND r.evidence_summary IS NULL AND r.moderator_notes IS NULL",
    },
];

/// Describes one copy without its content.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Entry {
    pub id: Uuid,
    pub source_table: String,
    pub source_key: Uuid,
    pub policy: String,
    pub archived_at: String,
    pub purge_after: String,
    pub restored_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RetentionArchive {
    pool: PgPool,
    key: Option<ArchiveKey>,
}

impl RetentionArchive {
    pub fn new(pool: PgPool, key: Option<ArchiveKey>) -> Self {
        Self { pool, key }
    }

    /// The cleanup exists only while its flag is on. It then reports a missing
    /// or invalid key on every run and removes no source data.
    pub fn configured(pool: PgPool, get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        (get(ENABLED_ENV).as_deref() == Some("true")).then(|| Self::operator(pool, get))
    }

    /// Operators can list and restore copies while the cleanup is off.
    pub fn operator(pool: PgPool, get: impl Fn(&str) -> Option<String>) -> Self {
        Self::new(pool, get(KEY_ENV).as_deref().and_then(ArchiveKey::parse))
    }

    /// Purge expired copies, then archive and remove due source data.
    /// Returns the number of source rows removed.
    pub async fn run(&self) -> Result<u64> {
        let started = Instant::now();
        self.purge(started).await?;
        let key = self.key.as_ref().ok_or(Error::Key)?;
        let mut moved = 0;
        let mut failure = None;
        'sources: for source in SOURCES {
            loop {
                let due = self.due(source).await?;
                let mut progress = 0;
                for id in &due {
                    if started.elapsed() >= BUDGET {
                        moved += progress;
                        break 'sources;
                    }
                    match self.archive(key, source, *id).await {
                        Ok(true) => progress += 1,
                        // Another worker or a disposal holds this row.
                        Ok(false) => {}
                        Err(error) => {
                            failure.get_or_insert(error);
                        }
                    }
                }
                moved += progress;
                if progress == 0 || due.len() < BATCH as usize {
                    break;
                }
            }
        }
        failure.map_or(Ok(moved), Err)
    }

    async fn purge(&self, started: Instant) -> Result<()> {
        // Backstop for a disposal that the trigger could not cover.
        let mut tx = self.begin().await?;
        sqlx::query(
            "DELETE FROM retention_archive a USING account_terminations t
             WHERE t.disposed_at IS NOT NULL AND a.account_ids @> ARRAY[t.account_id]",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        while started.elapsed() < BUDGET {
            let mut tx = self.begin().await?;
            let purged = sqlx::query(
                "DELETE FROM retention_archive WHERE id IN (
                    SELECT id FROM retention_archive WHERE purge_after<=statement_timestamp()
                    ORDER BY purge_after,id LIMIT $1 FOR UPDATE SKIP LOCKED)",
            )
            .bind(BATCH)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            tx.commit().await?;
            if purged < BATCH as u64 {
                break;
            }
        }
        Ok(())
    }

    async fn begin(&self) -> Result<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        Ok(tx)
    }

    /// Rows with a copy wait until it is purged, which keeps a restored row in place.
    async fn due(&self, source: &Source) -> Result<Vec<Uuid>> {
        let Source {
            row,
            from,
            due,
            accounts,
            ..
        } = source;
        let mut tx = self.begin().await?;
        let ids = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT due.id FROM (SELECT {row}.id,{accounts} AS account_ids FROM {from} WHERE {due}) due
             WHERE NOT EXISTS (SELECT FROM retention_archive a
                 WHERE a.source_table=$1 AND a.source_key=due.id)
               AND NOT EXISTS (SELECT FROM account_terminations t
                 WHERE t.disposed_at IS NOT NULL AND t.account_id=ANY(due.account_ids))
             ORDER BY due.id LIMIT $2"
        )))
        .bind(source.table)
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ids)
    }

    async fn archive(&self, key: &ArchiveKey, source: &Source, id: Uuid) -> Result<bool> {
        let Source {
            row,
            from,
            due,
            accounts,
            ..
        } = source;
        let mut tx = self.begin().await?;
        let record: Option<(Vec<Uuid>, String)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {accounts},to_jsonb({row})::text FROM {from}
             WHERE {row}.id=$1 AND {due} FOR UPDATE OF {row} SKIP LOCKED"
        )))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((accounts, record)) = record else {
            return Ok(false);
        };
        // Disposal locks its account first. Holding these locks prevents a copy
        // from being stored after the disposal has removed the others.
        let locked: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM accounts WHERE id=ANY($1) ORDER BY id FOR KEY SHARE SKIP LOCKED",
        )
        .bind(&accounts)
        .fetch_all(&mut *tx)
        .await?;
        if locked.len() != accounts.len() {
            return Ok(false);
        }
        let (nonce, payload) =
            key.seal(&context(source.policy, source.table, id), record.as_bytes())?;
        // A conflicting copy is an error, so the source stays as it is.
        let stored = sqlx::query(
            "INSERT INTO retention_archive
                 (source_table,source_key,policy,account_ids,nonce,payload,archived_at,purge_after)
             SELECT $1,$2,$3,$4,$5,$6,now(),now()+make_interval(days=>$7)
             WHERE NOT EXISTS (SELECT FROM account_terminations
                 WHERE account_id=ANY($4) AND disposed_at IS NOT NULL)",
        )
        .bind(source.table)
        .bind(id)
        .bind(source.policy)
        .bind(&accounts)
        .bind(&nonce[..])
        .bind(payload)
        .bind(ARCHIVE_DAYS)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if stored != 1 {
            return Ok(false);
        }
        let removed = sqlx::query(source.remove)
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if removed != 1 {
            return Err(Error::SourceChanged);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// List the copies that concern an account, without their content.
    pub async fn list(&self, actor: Uuid, account: Uuid) -> Result<Vec<Entry>> {
        let mut tx = self.begin().await?;
        authorize(&mut tx, actor, false).await?;
        Ok(sqlx::query_as(
            "SELECT id,source_table,source_key,policy,archived_at::text AS archived_at,
                    purge_after::text AS purge_after,restored_at::text AS restored_at
             FROM retention_archive
             WHERE account_ids @> ARRAY[$1::uuid] AND purge_after>now()
             ORDER BY id",
        )
        .bind(account)
        .fetch_all(&mut *tx)
        .await?)
    }

    /// Put one copy back. An existing source record is never overwritten.
    pub async fn restore(&self, actor: Uuid, id: Uuid) -> Result<()> {
        let key = self.key.as_ref().ok_or(Error::Key)?;
        let mut tx = self.begin().await?;
        authorize(&mut tx, actor, true).await?;
        let accounts: Vec<Uuid> =
            sqlx::query_scalar("SELECT account_ids FROM retention_archive WHERE id=$1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::NotFound)?;
        // Use the same lock order as account disposal.
        sqlx::query("SELECT id FROM accounts WHERE id=ANY($1) ORDER BY id FOR KEY SHARE")
            .bind(&accounts)
            .execute(&mut *tx)
            .await?;
        let copy: Option<ArchivedCopy> = sqlx::query_as(
            "SELECT source_table,source_key,policy,nonce,payload FROM retention_archive
             WHERE id=$1 AND purge_after>now() AND NOT EXISTS (SELECT FROM account_terminations
                 WHERE account_id=ANY(account_ids) AND disposed_at IS NOT NULL)
             FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let (table, source_key, policy, nonce, payload) = copy.ok_or(Error::NotFound)?;
        let source = SOURCES
            .iter()
            .find(|source| source.table == table)
            .ok_or(Error::NotFound)?;
        let record = key.open(&context(&policy, &table, source_key), &nonce, &payload)?;
        let restored = sqlx::query(source.restore)
            .bind(record)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if restored != 1 {
            return Err(Error::SourceExists);
        }
        sqlx::query(
            "UPDATE retention_archive SET restored_at=now(),purge_after=now()+make_interval(days=>$2)
             WHERE id=$1",
        )
        .bind(id)
        .bind(ARCHIVE_DAYS)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES($1,'identity.retention_restored',$2,'{}',jsonb_build_object(
                 'source_table',$3::text,'source_key',$4::uuid,'policy',$5::text),$6)",
        )
        .bind(actor)
        .bind(id.to_string())
        .bind(&table)
        .bind(source_key)
        .bind(&policy)
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Listing needs audit access. Restoring also needs role management.
async fn authorize(tx: &mut Transaction<'_, Postgres>, actor: Uuid, apply: bool) -> Result<()> {
    reconcile::authorize(tx, actor, apply)
        .await
        .map_err(|error| match error {
            super::Error::Database(error) => Error::Database(error),
            _ => Error::Unauthorized,
        })
}

impl oteryn_db::outbox::Cleanup for RetentionArchive {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async {
            let removed = self.run().await.map_err(|error| match error {
                Error::Database(error) => error.to_string(),
                error => error.to_string(),
            })?;
            if removed > 0 {
                tracing::info!(removed, "archived and removed expired personal data");
            }
            Ok(())
        })
    }
}

#[cfg(test)]
#[path = "retention_archive_tests.rs"]
mod tests;
