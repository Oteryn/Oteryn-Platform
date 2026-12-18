//! Private reporting and moderation for player, content, guild and Atlas reports.
//!
//! Behavioural reference: app/Support/Actions/ManagePlayerReport.php and
//! app/Support/Http/Requests/PlayerReportRequest.php. The plan additionally requires
//! a 30-day history, a ceiling of 20 pending reports and refusal after repeated
//! unjustified reports. T33 is absent from the base; this module needs only the
//! public account and browser-session APIs, not ticket internals.

use oteryn_admin::support::Error as StaffError;
use oteryn_identity::AccountId;
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

pub(crate) mod web;
pub use web::{configured_router, router};

/// Deployment policy. Defaults retain the reference's stricter pending limit.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub enabled: bool,
    pub pending_limit: u8,
    /// Rejections in the last 30 days; closed reports retain their rejection date.
    pub unjustified_limit: u8,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: false,
            pending_limit: 5,
            unjustified_limit: 3,
        }
    }
}
impl Policy {
    fn valid(self) -> bool {
        (1..=20).contains(&self.pending_limit) && self.unjustified_limit > 0
    }
}

/// Untrusted form input. Private report text is deliberately excluded from Debug.
#[derive(Clone, Deserialize)]
pub struct Submission {
    pub request_key: Uuid,
    pub report_type: String,
    pub category: String,
    pub target_reference: String,
    pub evidence_summary: Option<String>,
}
impl std::fmt::Debug for Submission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Submission").finish_non_exhaustive()
    }
}

pub const TYPES: &[&str] = &["player", "content", "guild"];
pub fn categories(report_type: &str) -> &'static [&'static str] {
    match report_type {
        "player" => &["harassment", "cheating", "name", "conduct", "other"],
        "content" => &[
            "illegal_content",
            "privacy",
            "spam",
            "misinformation",
            "other",
        ],
        "guild" => &[
            "name",
            "description",
            "harassment",
            "impersonation",
            "other",
        ],
        _ => &[],
    }
}
const MAX_TARGET_CHARS: usize = 160;
const MAX_EVIDENCE_CHARS: usize = 4000;

impl Submission {
    fn validate(&self) -> Result<(), Error> {
        if self.request_key.is_nil()
            || !categories(&self.report_type).contains(&self.category.as_str())
            || self.target_reference.trim().is_empty()
            || self.target_reference.chars().count() > MAX_TARGET_CHARS
            || self
                .evidence_summary
                .as_ref()
                .is_some_and(|v| v.chars().count() > MAX_EVIDENCE_CHARS)
            || self.target_reference.contains('\0')
            || self
                .evidence_summary
                .as_ref()
                .is_some_and(|v| v.contains('\0'))
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

/// Owner-safe projection: internal notes, assignee and reporter identifiers never leave storage.
#[derive(Clone, sqlx::FromRow)]
pub struct Report {
    pub id: Uuid,
    pub report_type: String,
    pub category: String,
    pub target_reference: String,
    pub evidence_summary: Option<String>,
    pub status: String,
    pub public_outcome: Option<String>,
    pub created_at: time::OffsetDateTime,
}
impl std::fmt::Debug for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Report")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
const PROJECTION: &str = "id, report_type, category, target_reference, evidence_summary, status, public_outcome, created_at";
const PAGE_SIZE: usize = 20;
const MAX_PAGE: u32 = 10_000;

fn status_key<'a>(report_type: &str, status: &'a str) -> &'a str {
    if report_type == "atlas" && status == "actioned" {
        "resolved"
    } else {
        status
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("reporting unavailable")]
    Disabled,
    #[error("invalid report")]
    Invalid,
    #[error("account access denied")]
    Forbidden,
    #[error("report not found")]
    NotFound,
    #[error("request key payload conflict")]
    Conflict,
    #[error("pending report limit reached")]
    PendingLimit,
    #[error("reporting blocked after unjustified reports")]
    UnjustifiedLimit,
    #[error("submission rate limit reached")]
    RateLimited,
    #[error("report storage unavailable")]
    Storage(#[from] sqlx::Error),
}

#[derive(Clone, Debug)]
pub struct Reports {
    pool: PgPool,
    policy: Policy,
}
impl Reports {
    pub fn new(pool: PgPool, policy: Policy) -> Self {
        Self { pool, policy }
    }
    fn available(&self) -> Result<(), Error> {
        if !self.policy.enabled || !self.policy.valid() {
            return Err(Error::Disabled);
        }
        Ok(())
    }
    // Locking the account serializes limits and idempotency across every process.
    async fn account(tx: &mut Transaction<'_, Postgres>, owner: AccountId) -> Result<(), Error> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(owner)
                .fetch_optional(&mut **tx)
                .await?;
        match status.as_deref() {
            Some("active" | "pending_verification") => Ok(()),
            _ => Err(Error::Forbidden),
        }
    }
    pub async fn submit(&self, owner: AccountId, input: Submission) -> Result<Report, Error> {
        self.submit_with_session(owner, input, None).await
    }

    async fn submit_with_session(
        &self,
        owner: AccountId,
        input: Submission,
        session: Option<&BrowserSession>,
    ) -> Result<Report, Error> {
        self.available()?;
        let mut tx = self.pool.begin().await?;
        Self::account(&mut tx, owner).await?;
        let result = self.submit_in(&mut tx, owner, input, None).await;
        if !matches!(result, Err(Error::Storage(_))) {
            if let Some(session) = session
                && !session.live_in(&mut tx).await?
            {
                return Err(Error::Forbidden);
            }
            tx.commit().await?;
        }
        result
    }

    /// File a forum post report within the caller's visibility/ownership transaction.
    /// The caller must hold the reporting account and thread locks and verify the post.
    pub async fn submit_forum_in(
        &self,
        db: &mut PgConnection,
        owner: AccountId,
        post: Uuid,
        category: String,
        evidence: String,
    ) -> Result<Report, Error> {
        self.available()?;
        self.submit_in(
            db,
            owner,
            Submission {
                request_key: oteryn_core::new_id(),
                report_type: "content".into(),
                category,
                target_reference: format!("forum:{post}"),
                evidence_summary: Some(evidence),
            },
            Some(post),
        )
        .await
    }

    async fn submit_in(
        &self,
        db: &mut PgConnection,
        owner: AccountId,
        input: Submission,
        forum_post: Option<Uuid>,
    ) -> Result<Report, Error> {
        let (column, key) = match forum_post {
            Some(post) => ("forum_post_id", post),
            None => ("request_key", input.request_key),
        };
        let existing = sqlx::query_as::<_, Report>(AssertSqlSafe(format!(
            "SELECT {PROJECTION} FROM player_reports WHERE reporter_account_id=$1 AND {column}=$2"
        )))
        .bind(owner)
        .bind(key)
        .fetch_optional(&mut *db)
        .await?;
        let validated = input.validate().and_then(|()| {
            if forum_post.is_some()
                && input.evidence_summary.as_deref().is_none_or(|evidence| {
                    evidence.trim().is_empty()
                        || evidence
                            .chars()
                            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
                })
            {
                return Err(Error::Invalid);
            }
            Ok(())
        });
        let evidence = input
            .evidence_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let same_submission = |report: &Report| {
            report.report_type == input.report_type
                && report.category == input.category
                && report.target_reference == input.target_reference.trim()
                && report.evidence_summary.as_deref() == evidence
        };
        let existing = match existing {
            Some(report)
                if forum_post.is_some() && validated.is_ok() && same_submission(&report) =>
            {
                return Ok(report);
            }
            other => other,
        };
        let allowed = sqlx::query_scalar::<_, i32>("INSERT INTO player_report_submission_limits (account_id, attempts) VALUES ($1,1) ON CONFLICT (account_id) DO UPDATE SET attempts=CASE WHEN player_report_submission_limits.window_started_at <= now()-interval '1 minute' THEN 1 ELSE player_report_submission_limits.attempts+1 END, window_started_at=CASE WHEN player_report_submission_limits.window_started_at <= now()-interval '1 minute' THEN now() ELSE player_report_submission_limits.window_started_at END, updated_at=now() WHERE player_report_submission_limits.window_started_at <= now()-interval '1 minute' OR player_report_submission_limits.attempts < 3 RETURNING attempts")
            .bind(owner).fetch_optional(&mut *db).await?;
        if allowed.is_none() {
            return Err(Error::RateLimited);
        }
        validated?;
        if let Some(report) = existing {
            return same_submission(&report)
                .then_some(report)
                .ok_or(Error::Conflict);
        }
        let rejected: i64 = sqlx::query_scalar("SELECT count(*) FROM player_reports WHERE reporter_account_id=$1 AND rejected_at >= now()-interval '30 days'")
            .bind(owner).fetch_one(&mut *db).await?;
        if rejected >= i64::from(self.policy.unjustified_limit) {
            return Err(Error::UnjustifiedLimit);
        }
        let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM player_reports WHERE reporter_account_id=$1 AND status IN ('submitted','reviewing')")
            .bind(owner).fetch_one(&mut *db).await?;
        if pending >= i64::from(self.policy.pending_limit) {
            return Err(Error::PendingLimit);
        }
        let (column, value, conflict) = if forum_post.is_some() {
            (
                ",forum_post_id",
                ",$8",
                "ON CONFLICT (reporter_account_id,forum_post_id) WHERE forum_post_id IS NOT NULL DO NOTHING",
            )
        } else {
            ("", "", "")
        };
        let query = sqlx::query_as::<_, Report>(AssertSqlSafe(format!(
            "INSERT INTO player_reports (id,reporter_account_id,request_key,report_type,category,target_reference,evidence_summary{column})
             VALUES ($1,$2,$3,$4,$5,$6,$7{value}) {conflict} RETURNING {PROJECTION}"
        ))).bind(oteryn_core::new_id()).bind(owner).bind(input.request_key).bind(input.report_type).bind(input.category)
            .bind(input.target_reference.trim()).bind(evidence);
        let query = if let Some(id) = forum_post {
            query.bind(id)
        } else {
            query
        };
        let report = query.fetch_optional(db).await?;
        report.ok_or(Error::Conflict)
    }
    pub async fn list(&self, owner: AccountId, page: u32) -> Result<Vec<Report>, Error> {
        self.history_page(owner, page)
            .await
            .map(|(reports, _)| reports)
    }
    async fn history_page(
        &self,
        owner: AccountId,
        page: u32,
    ) -> Result<(Vec<Report>, bool), Error> {
        self.available()?;
        if !(1..=MAX_PAGE).contains(&page) {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool.begin().await?;
        Self::account(&mut tx, owner).await?;
        let mut rows = sqlx::query_as(AssertSqlSafe(format!("SELECT {PROJECTION} FROM support_report_queue WHERE reporter_account_id=$1 AND (created_at >= now()-interval '30 days' OR (report_type='atlas' AND processed_at >= now()-interval '30 days')) ORDER BY created_at DESC,id DESC LIMIT $2 OFFSET $3")))
            .bind(owner).bind((PAGE_SIZE + 1) as i64).bind(i64::from(page-1) * PAGE_SIZE as i64).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let has_next = rows.len() > PAGE_SIZE && page < MAX_PAGE;
        rows.truncate(PAGE_SIZE);
        Ok((rows, has_next))
    }
    pub async fn get(&self, owner: AccountId, id: Uuid) -> Result<Report, Error> {
        self.available()?;
        let mut tx = self.pool.begin().await?;
        Self::account(&mut tx, owner).await?;
        let report = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {PROJECTION} FROM support_report_queue WHERE reporter_account_id=$1 AND id=$2"
        )))
        .bind(owner)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?;
        tx.commit().await?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests;

/// The stored shape of a Platform sanction a report can link to.
#[derive(Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub(crate) enum SanctionSource {
    Legacy,
    Typed,
    Registered,
}

#[derive(sqlx::FromRow)]
pub(crate) struct ReportSanction {
    pub(crate) account_id: Uuid,
    pending: bool,
    source: SanctionSource,
}

impl ReportSanction {
    pub(crate) async fn lock(&self, db: &mut PgConnection, id: Uuid) -> Result<(), sqlx::Error> {
        let query = match self.source {
            SanctionSource::Typed => {
                "SELECT id FROM support_enforcement_decisions WHERE id=$1 AND account_id=$2 FOR SHARE"
            }
            SanctionSource::Legacy => {
                "SELECT id FROM sanctions WHERE id=$1 AND account_id=$2 FOR SHARE"
            }
            SanctionSource::Registered => {
                "SELECT sanction_id FROM support_appeal_workflows
                 WHERE sanction_id=$1 AND owner_id=$2 FOR SHARE"
            }
        };
        sqlx::query(query)
            .bind(id)
            .bind(self.account_id)
            .fetch_one(db)
            .await?;
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct ModerationRecord {
    status: String,
    lock_version: i64,
    report_type: String,
    target_reference: String,
    assigned_to: Option<Uuid>,
    sanction_id: Option<Uuid>,
    verified_target_account_id: Option<Uuid>,
    public_outcome: Option<String>,
    moderator_notes: Option<String>,
}

impl ModerationRecord {
    fn audit(&self) -> serde_json::Value {
        let digest =
            |value: Option<&str>| value.map(|text| hex::encode(Sha256::digest(text.as_bytes())));
        serde_json::json!({
            "status": self.status,
            "lock_version": self.lock_version,
            "assigned_to": self.assigned_to,
            "sanction_id": self.sanction_id,
            "verified_target_account_id": self.verified_target_account_id,
            "public_outcome_sha256": digest(self.public_outcome.as_deref()),
            "moderator_notes_sha256": digest(self.moderator_notes.as_deref()),
        })
    }
}

impl Reports {
    pub(crate) async fn report_sanction(
        &self,
        db: &mut PgConnection,
        id: Uuid,
    ) -> Result<ReportSanction, StaffError> {
        // A stored Platform decision stays linkable whatever the current Game
        // configuration. A registered N009 decision has no local sanction row.
        let mut matches: Vec<ReportSanction> = sqlx::query_as(
            "SELECT account_id, status='pending' AS pending, 'legacy' AS source
             FROM sanctions WHERE id=$1
             UNION ALL
             SELECT account_id, false, 'typed' FROM support_enforcement_decisions WHERE id=$1
             UNION ALL
             SELECT a.owner_id, false, 'registered'
             FROM support_appeal_workflows a
             JOIN LATERAL (
                 SELECT account_id, kind FROM support_sanction_export_revisions
                 WHERE sanction_stream_id=a.sanction_id
                 ORDER BY decision_revision DESC LIMIT 1
             ) d ON d.account_id=a.owner_id AND d.kind IN (1,2)
             WHERE a.sanction_id=$1 AND NOT a.typed_enforcement
               AND NOT EXISTS (SELECT 1 FROM sanctions s WHERE s.id=a.sanction_id)
               AND NOT EXISTS (SELECT 1 FROM support_enforcement_decisions t WHERE t.id=a.sanction_id)",
        )
        .bind(id)
        .fetch_all(db)
        .await
        .map_err(|_| StaffError::Unavailable)?;
        let sanction = matches.pop().ok_or(StaffError::NotFound)?;
        if !matches.is_empty() {
            return Err(StaffError::Conflict);
        }
        Ok(sanction)
    }

    /// Staff domain mutation in the caller's authorization/audit transaction.
    pub(crate) async fn staff_apply(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        actor: Uuid,
        binding: (Uuid, i64),
        command: &oteryn_admin::support::Command,
        notifications: Option<&oteryn_notify::Notifications>,
    ) -> Result<(serde_json::Value, serde_json::Value), oteryn_admin::support::Error> {
        use oteryn_admin::support::Command;
        command.validate()?;
        let (id, version) = binding;
        let owner: Uuid =
            sqlx::query_scalar("SELECT q.reporter_account_id FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas' WHERE q.id=$1 AND ($2 OR q.report_type='atlas' OR p.forum_post_id IS NOT NULL)")
                .bind(id)
                .bind(self.available().is_ok())
                .fetch_optional(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?
                .ok_or(StaffError::NotFound)?;
        // Staff resolve existing reports even when their reporter is suspended
        // or closed; submission/owner-access admission does not govern moderation.
        let owner_state: String =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(owner)
                .fetch_optional(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?
                .ok_or(StaffError::Denied)?;
        if !matches!(
            owner_state.as_str(),
            "active" | "pending_verification" | "suspended" | "closed"
        ) {
            return Err(StaffError::Denied);
        }
        // The adapter locks the underlying report in prepare before authorization.
        let lookup = "SELECT q.status,q.lock_version,q.report_type,q.target_reference,
            coalesce(p.assigned_to,a.assigned_to) AS assigned_to,
            coalesce(p.sanction_id,p.enforcement_decision_id,p.registered_sanction_id) AS sanction_id,p.verified_target_account_id,
            q.public_outcome,q.moderator_notes FROM support_report_queue q
            LEFT JOIN player_reports p ON q.report_type<>'atlas' AND p.id=q.id
            LEFT JOIN atlas_map_reports a ON q.report_type='atlas' AND a.id=q.id WHERE q.id=$1";
        let mut before: ModerationRecord = sqlx::query_as(AssertSqlSafe(lookup))
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| StaffError::Unavailable)?
            .ok_or(StaffError::NotFound)?;
        if before.lock_version != version {
            return Err(StaffError::Conflict);
        }
        command.transition(&before.status)?;
        let (status, public_outcome, moderator_notes, clear_moderator_notes, linked) = match command
        {
            Command::VerifyReportTarget { target } => {
                if before.report_type != "player"
                    || before
                        .target_reference
                        .parse::<Uuid>()
                        .is_ok_and(|id| id != *target)
                {
                    return Err(StaffError::Invalid);
                }
                if before.verified_target_account_id == Some(*target) {
                    return Err(StaffError::Conflict);
                }
                // The adapter locked the selected account before locking this report.
                let known: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT FROM accounts WHERE id=$1)")
                        .bind(target)
                        .fetch_one(&mut **tx)
                        .await
                        .map_err(|_| StaffError::Unavailable)?;
                if !known {
                    return Err(StaffError::NotFound);
                }
                let previous = before.audit();
                before.lock_version = sqlx::query_scalar(
                    "UPDATE player_reports SET verified_target_account_id=$2,
                         lock_version=lock_version+1,updated_at=clock_timestamp()
                     WHERE id=$1 RETURNING lock_version",
                )
                .bind(id)
                .bind(target)
                .fetch_one(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?;
                before.verified_target_account_id = Some(*target);
                return Ok((previous, before.audit()));
            }
            Command::Moderate {
                status,
                public_outcome,
                moderator_notes,
                clear_moderator_notes,
            } => (
                status.as_str(),
                public_outcome.as_str(),
                Some(moderator_notes.trim()).filter(|notes| !notes.is_empty()),
                *clear_moderator_notes,
                None,
            ),
            Command::LinkSanction {
                sanction,
                public_outcome,
            } => (
                "actioned",
                public_outcome.as_str(),
                None,
                false,
                Some(*sanction),
            ),
            _ => return Err(StaffError::Invalid),
        };
        let (legacy_sanction, enforcement_decision, registered_sanction) = if let Some(id) = linked
        {
            if before.report_type != "player" {
                return Err(StaffError::Invalid);
            }
            // Preparation holds a share lock on the selected decision and an
            // update lock on this report. Re-read the decision under those locks.
            let sanction = self.report_sanction(tx, id).await?;
            if sanction.pending {
                return Err(StaffError::NotFound);
            }
            if before.verified_target_account_id != Some(sanction.account_id) {
                return Err(StaffError::Invalid);
            }
            match sanction.source {
                SanctionSource::Legacy => (Some(id), None, None),
                SanctionSource::Typed => (None, Some(id), None),
                SanctionSource::Registered => (None, None, Some(id)),
            }
        } else {
            (None, None, None)
        };
        let report_type = before.report_type.as_str();
        let update = if report_type == "atlas" {
            "UPDATE atlas_map_reports SET
                status=CASE $2 WHEN 'actioned' THEN 'resolved' WHEN 'rejected' THEN 'rejected' ELSE status END,
                moderation_phase=CASE WHEN $2 IN ('reviewing','closed') THEN $2 END,
                public_outcome=nullif(btrim($3),''),
                moderator_notes=CASE WHEN $6 THEN NULL ELSE coalesce($4,moderator_notes) END,
                assigned_to=$5,lock_version=lock_version+1,
                processed_at=CASE WHEN $2 IN ('actioned','rejected','closed') THEN clock_timestamp() ELSE processed_at END,
                updated_at=clock_timestamp()
              WHERE id=$1"
        } else {
            "UPDATE player_reports SET
                status=$2,public_outcome=nullif(btrim($3),''),
                moderator_notes=CASE WHEN $6 THEN NULL ELSE coalesce($4,moderator_notes) END,
                assigned_to=$5,
                sanction_id=CASE WHEN $8::uuid IS NULL AND $9::uuid IS NULL
                    THEN coalesce($7,sanction_id) END,
                enforcement_decision_id=CASE WHEN $7::uuid IS NULL AND $9::uuid IS NULL
                    THEN coalesce($8,enforcement_decision_id) END,
                registered_sanction_id=CASE WHEN $7::uuid IS NULL AND $8::uuid IS NULL
                    THEN coalesce($9,registered_sanction_id) END,
                lock_version=lock_version+1,
                processed_at=CASE WHEN $2 IN ('actioned','rejected','closed') THEN clock_timestamp() ELSE processed_at END,
                updated_at=clock_timestamp()
              WHERE id=$1"
        };
        let query = sqlx::query(AssertSqlSafe(update))
            .bind(id)
            .bind(status)
            .bind(public_outcome)
            .bind(moderator_notes)
            .bind(actor)
            .bind(clear_moderator_notes);
        let query = if report_type == "atlas" {
            query
        } else {
            query
                .bind(legacy_sanction)
                .bind(enforcement_decision)
                .bind(registered_sanction)
        };
        let updated = query
            .execute(&mut **tx)
            .await
            .map_err(|_| StaffError::Unavailable)?;
        if updated.rows_affected() != 1 {
            return Err(StaffError::NotFound);
        }
        crate::tickets::staff::notify(tx, notifications, owner, |locale| {
            web::moderation_notice(
                web::Locale::from(locale).0,
                status_key(report_type, status),
                public_outcome,
            )
        })
        .await?;
        let after: ModerationRecord = sqlx::query_as(AssertSqlSafe(lookup))
            .bind(id)
            .fetch_one(&mut **tx)
            .await
            .map_err(|_| StaffError::Unavailable)?;
        Ok((before.audit(), after.audit()))
    }
}
