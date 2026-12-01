use super::*;
use crate::coin_store::audit_order;
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction, types::Json};
use time::Duration;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    #[default]
    Charges,
    Refunds,
    Disputes,
    Payouts,
    Statements,
    Local,
}

impl Phase {
    fn advance(self) -> Self {
        match self {
            Self::Charges => Self::Refunds,
            Self::Refunds => Self::Disputes,
            Self::Disputes => Self::Payouts,
            Self::Payouts => Self::Statements,
            Self::Statements | Self::Local => Self::Local,
        }
    }

    fn stream(self) -> &'static str {
        match self {
            Self::Charges => "charges",
            Self::Refunds => "refunds",
            Self::Disputes => "disputes",
            Self::Payouts => "payouts",
            Self::Statements => "statements",
            Self::Local => "local",
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Cursor {
    phase: Phase,
    after: Option<String>,
    statement_after: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Progress {
    id: Uuid,
    generation: i64,
    window_start: OffsetDateTime,
    window_end: OffsetDateTime,
    cursor: Json<Cursor>,
}

impl Reconciliation {
    pub(super) async fn run(&self) -> Result<(), Error> {
        let provider = &self.0;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        let end = sqlx::query_scalar(
            "SELECT LEAST(date_trunc('hour', clock_timestamp(), 'UTC') - interval '1 hour',
                (SELECT max(window_end) + interval '72 hours' FROM payment_reconciliation_runs
                 WHERE environment=$1 AND merchant=$2))",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .fetch_one(&provider.pool)
        .await?;
        self.scan(Window {
            start: end - Duration::days(3),
            end,
        })
        .await
    }

    pub(super) async fn scan(&self, window: Window) -> Result<(), Error> {
        let provider = &self.0;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        // Yield before the outbox delivery deadline. A committed page is never reread
        // on restart. The next scheduled delivery resumes at the same window.
        let work = async {
            let mut verified = false;
            for _ in 0..64 {
                let Some(progress) = self.progress(window, merchant).await? else {
                    break;
                };
                if !verified {
                    provider.verify_merchant(merchant).await?;
                    verified = true;
                }
                if self.step(&progress, merchant).await? {
                    break;
                }
            }
            Ok(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(24), work)
            .await
            .unwrap_or(Ok(()))
    }

    async fn progress(&self, window: Window, merchant: &str) -> Result<Option<Progress>, Error> {
        let provider = &self.0;
        let scope = (&provider.environment, merchant);
        sqlx::query(
            "DELETE FROM stripe_reconciliation_progress p USING payment_reconciliation_runs r
             WHERE p.environment=$1 AND p.merchant=$2
               AND r.environment=p.environment AND r.merchant=p.merchant AND r.window_end=p.window_end",
        )
        .bind(scope.0).bind(scope.1).execute(&provider.pool).await?;
        // Separate statements let the SELECT see a concurrent worker's committed row.
        sqlx::query(
            "INSERT INTO stripe_reconciliation_progress(environment,merchant,window_start,window_end)
             SELECT $1,$2,$3,$4
             WHERE NOT EXISTS (SELECT FROM payment_reconciliation_runs
                               WHERE environment=$1 AND merchant=$2 AND window_end=$4)
             ON CONFLICT DO NOTHING",
        )
        .bind(scope.0).bind(scope.1).bind(window.start).bind(window.end)
        .execute(&provider.pool).await?;
        Ok(sqlx::query_as(
            "SELECT p.id,p.generation,p.window_start,p.window_end,p.cursor
             FROM stripe_reconciliation_progress p
             WHERE p.environment=$1 AND p.merchant=$2
               AND NOT EXISTS (SELECT FROM payment_reconciliation_runs r WHERE
                    r.environment=p.environment AND r.merchant=p.merchant AND r.window_end=p.window_end)",
        )
        .bind(scope.0).bind(scope.1)
        .fetch_optional(&provider.pool).await?)
    }

    async fn step(&self, progress: &Progress, merchant: &str) -> Result<bool, Error> {
        let provider = &self.0;
        let scope = (&provider.pool, provider.environment.as_str(), merchant);
        let window = Window {
            start: progress.window_start,
            end: progress.window_end,
        };
        let phase = progress.cursor.phase;
        let after = progress.cursor.after.as_deref();
        match phase {
            Phase::Local => {
                let local = local_facts(
                    scope.0,
                    scope.1,
                    scope.2,
                    window,
                    &BTreeMap::new(),
                    Some(progress.id),
                )
                .await?;
                if local.is_empty() {
                    if let Some(mut tx) = progress.advance(scope.0, &progress.cursor).await? {
                        self.publish(&mut tx, progress, merchant).await?;
                        tx.commit().await?;
                        return Ok(true);
                    }
                } else {
                    let remote = provider.lookup_facts(local.keys().cloned()).await?;
                    if let Some(mut tx) = progress.advance(scope.0, &progress.cursor).await? {
                        observe(&mut tx, progress.id, &local, &remote).await?;
                        tx.commit().await?;
                    }
                }
            }
            Phase::Statements => self.statement_step(progress).await?,
            _ => {
                let page = provider.list_facts(window, phase, after).await?;
                // Provider references also select local effects outside this window.
                let named_only = Window {
                    start: window.end,
                    end: window.end,
                };
                let local =
                    local_facts(scope.0, scope.1, scope.2, named_only, &page.facts, None).await?;
                let cursor = if page.has_more {
                    Cursor {
                        phase,
                        after: page.references.last().cloned(),
                        statement_after: None,
                    }
                } else {
                    Cursor {
                        phase: phase.advance(),
                        ..Cursor::default()
                    }
                };
                if let Some(mut tx) = progress.advance(scope.0, &cursor).await? {
                    let inserted = sqlx::query(
                        "INSERT INTO stripe_reconciliation_seen(scan_id,stream,reference)
                         SELECT $1,$2,unnest($3::text[]) ON CONFLICT DO NOTHING",
                    )
                    .bind(progress.id)
                    .bind(phase.stream())
                    .bind(&page.references)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                    if inserted != page.references.len() as u64 {
                        return Err(Error::Unavailable);
                    }
                    observe(&mut tx, progress.id, &local, &page.facts).await?;
                    tx.commit().await?;
                }
            }
        }
        Ok(false)
    }

    async fn statement_step(&self, progress: &Progress) -> Result<(), Error> {
        let provider = &self.0;
        let after = progress.cursor.after.as_deref();
        let payout: Option<(String, Json<Remote>)> = sqlx::query_as(
            "SELECT reference,provider_evidence FROM stripe_reconciliation_observations
             WHERE scan_id=$1 AND kind='payout' AND provider_evidence->'fact'->>'status'='completed'
               AND provider_evidence->'statement'='null'::jsonb
               AND ($2::text IS NULL OR reference >= $2)
               AND (NOT $3 OR reference=$2)
             ORDER BY reference LIMIT 1",
        )
        .bind(progress.id)
        .bind(after)
        .bind(progress.cursor.statement_after.is_some())
        .fetch_optional(&provider.pool)
        .await?;
        let Some((id, Json(mut payout))) = payout else {
            if progress.cursor.statement_after.is_some() {
                // A concurrent worker already finished this statement.
                return Ok(());
            }
            let cursor = Cursor {
                phase: Phase::Local,
                ..Cursor::default()
            };
            if let Some(tx) = progress.advance(&provider.pool, &cursor).await? {
                tx.commit().await?;
            }
            return Ok(());
        };
        let page = provider
            .statement_page(&id, progress.cursor.statement_after.as_deref())
            .await?;
        let cursor = Cursor {
            phase: Phase::Statements,
            after: Some(id.clone()),
            statement_after: page
                .data
                .last()
                .filter(|_| page.has_more)
                .map(|row| row.id.clone()),
        };
        let Some(mut tx) = progress.advance(&provider.pool, &cursor).await? else {
            return Ok(());
        };
        let entries: Vec<_> = page.data.iter().map(|row| {
            let encoded = serde_json::to_string(row).map_err(|_| Error::InvalidInput)?;
            Ok(json!({
                "reference": row.id, "entry": encoded,
                "component": row.is_component(&payout.fact), "valid": row.valid(&payout.fact), "net": row.net,
            }))
        }).collect::<Result<_, Error>>()?;
        let inserted = sqlx::query(
            "INSERT INTO stripe_reconciliation_statement_entries (scan_id,reference,entry,component,valid,net)
             SELECT $1,reference,entry,component,valid,net FROM jsonb_to_recordset($2::jsonb)
               AS e(reference text,entry text,component boolean,valid boolean,net bigint)
             ON CONFLICT DO NOTHING",
        )
        .bind(progress.id).bind(Json(&entries)).execute(&mut *tx).await?.rows_affected();
        if inserted != entries.len() as u64 {
            return Err(Error::Unavailable);
        }
        if !page.has_more {
            let (count, net, digest): (i64, Option<i64>, String) = sqlx::query_as(
                "SELECT count(*) FILTER (WHERE component),
                        CASE WHEN bool_and(valid) AND $2 AND
                             sum(net) FILTER (WHERE component) BETWEEN -9223372036854775808 AND 9223372036854775807
                        THEN (sum(net) FILTER (WHERE component))::bigint END,
                        encode(sha256(convert_to('[' || COALESCE(string_agg(entry,',' ORDER BY reference COLLATE \"C\"),'') || ']', 'UTF8')), 'hex')
                 FROM stripe_reconciliation_statement_entries WHERE scan_id=$1",
            )
            .bind(progress.id).bind(payout.fact.binding.is_some()).fetch_one(&mut *tx).await?;
            payout.statement = Some(PayoutStatement {
                count: usize::try_from(count).map_err(|_| Error::InvalidInput)?,
                net,
                digest,
            });
            observe(
                &mut tx,
                progress.id,
                &BTreeMap::new(),
                &BTreeMap::from([(("payout", id), payout)]),
            )
            .await?;
            sqlx::query("DELETE FROM stripe_reconciliation_statement_entries WHERE scan_id=$1")
                .bind(progress.id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn publish(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        progress: &Progress,
        merchant: &str,
    ) -> Result<(), Error> {
        let environment = &self.0.environment;
        let run: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO payment_reconciliation_runs (environment,merchant,window_start,window_end)
             VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(environment)
        .bind(merchant)
        .bind(progress.window_start)
        .bind(progress.window_end)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(run) = run {
            let inserted = sqlx::query(
                "INSERT INTO payment_reconciliation_discrepancies
                    (first_run_id,environment,merchant,kind,reference,reason,local_evidence,provider_evidence,evidence_sha256)
                 SELECT $1,$2,$3,kind,reference,reason,local_evidence,provider_evidence,evidence_sha256
                 FROM stripe_reconciliation_observations WHERE scan_id=$4 AND reason IS NOT NULL
                 ON CONFLICT DO NOTHING",
            )
            .bind(run).bind(environment).bind(merchant).bind(progress.id)
            .execute(&mut **tx).await?.rows_affected();
            let (local, provider, discrepancies, digest): (i64, i64, i64, String) = sqlx::query_as(
                "SELECT count(local_evidence),count(provider_evidence),count(reason),
                        encode(sha256(convert_to(COALESCE(string_agg(jsonb_build_array(kind,reference,evidence_sha256)::text,'' ORDER BY kind COLLATE \"C\",reference COLLATE \"C\"),''),'UTF8')),'hex')
                 FROM stripe_reconciliation_observations WHERE scan_id=$1",
            )
            .bind(progress.id).fetch_one(&mut **tx).await?;
            audit_order(
                tx, None, "stripe.payment_reconciliation.completed", &run.to_string(), run, Value::Null,
                json!({
                    "environment": environment, "merchant": merchant,
                    "window_start": progress.window_start.unix_timestamp(),
                    "window_end": progress.window_end.unix_timestamp(),
                    "local_records": local, "provider_records": provider, "discrepancies": discrepancies,
                    "new_discrepancies": inserted, "sha256": digest
                }),
            ).await?;
        }
        sqlx::query("DELETE FROM stripe_reconciliation_progress WHERE id=$1")
            .bind(progress.id)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}

impl Progress {
    // Take a short write lock only after HTTP. A stale worker cannot publish over
    // a newer cursor even when its response arrives after an outbox lease expires.
    async fn advance(
        &self,
        pool: &PgPool,
        cursor: &Cursor,
    ) -> Result<Option<Transaction<'static, Postgres>>, Error> {
        let mut tx = pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let changed = sqlx::query(
            "UPDATE stripe_reconciliation_progress SET generation=generation+1,cursor=$3
             WHERE id=$1 AND generation=$2",
        )
        .bind(self.id)
        .bind(self.generation)
        .bind(Json(cursor))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        Ok((changed == 1).then_some(tx))
    }
}

async fn observe(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    local: &BTreeMap<Key, Local>,
    remote: &BTreeMap<Key, Remote>,
) -> Result<(), Error> {
    let keys = local
        .keys()
        .chain(remote.keys().filter(|key| !local.contains_key(*key)));
    let mut rows = Vec::new();
    for key @ (kind, reference) in keys {
        let (left, right) = (local.get(key), remote.get(key));
        rows.push(json!({
            "kind": kind, "reference": reference, "reason": discrepancy_reason(kind, left, right),
            "local_evidence": left, "provider_evidence": right, "evidence_sha256": evidence_digest(&(left, right))?,
        }));
    }
    sqlx::query(
        "INSERT INTO stripe_reconciliation_observations
             (scan_id,kind,reference,reason,local_evidence,provider_evidence,evidence_sha256)
         SELECT $1,kind,reference,reason,NULLIF(local_evidence,'null'),NULLIF(provider_evidence,'null'),evidence_sha256
         FROM jsonb_to_recordset($2::jsonb) AS o(kind text,reference text,reason text,
             local_evidence jsonb,provider_evidence jsonb,evidence_sha256 text)
         ON CONFLICT (scan_id,kind,reference) DO UPDATE SET reason=EXCLUDED.reason,
             local_evidence=EXCLUDED.local_evidence,provider_evidence=EXCLUDED.provider_evidence,
             evidence_sha256=EXCLUDED.evidence_sha256",
    )
    .bind(id).bind(Json(rows)).execute(&mut **tx).await?;
    Ok(())
}
