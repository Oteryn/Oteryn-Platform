//! T82 owner-private weekly reports, annotations and downloads.
//!
//! The source rechecks privacy, retention, ownership, restore and completeness
//! on every call. Weekly reports require authoritative interval coverage.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use std::{future::Future, pin::Pin, sync::Arc};
use time::OffsetDateTime;
use uuid::Uuid;

pub mod http;
mod render;
mod source;
pub mod weekly;
mod weekly_notes;

pub type Result<T> = std::result::Result<T, Error>;
pub type SourceFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Disabled,
    Denied,
    Invalid,
    Conflict,
    UnconfirmedHandoff,
    Unavailable,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    pub enabled: bool,
    pub weekly_email: bool,
}

impl Flags {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            enabled: get("OTERYN_JOURNAL_REPORTS_ENABLED").as_deref() == Some("true"),
            weekly_email: get(weekly::DELIVERY_MODE_ENV).as_deref() == Some("smtp"),
        }
    }

    fn email_delivery(self) -> bool {
        self.enabled && self.weekly_email
    }
}

#[derive(Debug, Default)]
pub(crate) struct EmailPreference {
    enabled: bool,
    revision: i64,
    news_enabled: bool,
    journal_opted_out: bool,
}

/// UTC Monday 00:00 inclusive to next Monday exclusive, only completed weeks.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Week {
    pub start: i64,
    pub end: i64,
}
impl Week {
    pub fn new(start: i64, now: i64) -> Result<Self> {
        let week = Self::closed(start, now)?;
        // G-9's shorter proposed 90-day retention wins over the plan's 365 days.
        if start < now.saturating_sub(90 * 86400) {
            return Err(Error::Denied);
        }
        Ok(week)
    }

    // Private weekly notes do not depend on the Game journal retention window.
    fn closed(start: i64, now: i64) -> Result<Self> {
        let end = start.checked_add(604800).ok_or(Error::Invalid)?;
        if start < 345600 || (start - 345600) % 604800 != 0 || end > now {
            return Err(Error::Invalid);
        }
        Ok(Self { start, end })
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TargetKind {
    Session,
    Character,
}
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub kind: TargetKind,
    pub id: Uuid,
}
impl Target {
    fn kind(self) -> &'static str {
        match self.kind {
            TargetKind::Session => "session",
            TargetKind::Character => "character",
        }
    }
    fn validate(self) -> Result<()> {
        if self.id.get_version_num() != 7 {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

/// Platform projection, never an ingest wire schema. Decimal counters serialize as
/// strings to preserve exact integers in downstream JSON consumers.
#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub id: Uuid,
    pub character_id: Uuid,
    #[serde(serialize_with = "decimal_revision")]
    pub character_revision: u64,
    pub started_at: i64,
    pub ended_at: i64,
    pub duration_seconds: u64,
    pub experience_gained: String,
    pub experience_lost: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct Drop {
    pub event_id: Uuid,
    pub session_id: Uuid,
    pub occurred_at: i64,
    pub item_key: String,
    pub quantity: String,
}
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub account_id: Uuid,
    /// Must prove the whole requested interval, including known-empty intervals.
    pub covered_start: i64,
    pub covered_end: i64,
    pub complete: bool,
    pub sessions: Vec<Session>,
    pub drops: Vec<Drop>,
}

/// Trusted Platform adapter, never populated from browser JSON. The adapter must
/// fence serving at the authoritative transfer cut and suppress stale/ambiguous
/// evidence. Staff privilege is not journal access. Session selection uses end
/// time in [week.start, week.end), avoiding splitting or counting sessions twice.
/// Drops belong to selected sessions and are already included in session loot.
pub trait JournalSource: std::fmt::Debug + Send + Sync {
    fn snapshot(&self, account: Uuid, week: Week) -> SourceFuture<'_, Snapshot>;
    /// Hold the authorization fences through the caller's transaction and
    /// return the earliest update time for a note in this ownership period.
    fn authorize<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
        target: Target,
    ) -> SourceFuture<'a, OffsetDateTime>;
}
#[derive(Debug)]
pub struct DenySource;
impl JournalSource for DenySource {
    fn snapshot(&self, _: Uuid, _: Week) -> SourceFuture<'_, Snapshot> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    fn authorize<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: Uuid,
        _: Target,
    ) -> SourceFuture<'a, OffsetDateTime> {
        Box::pin(async { Err(Error::Denied) })
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u8,
    pub week: Week,
    pub session_count: usize,
    pub duration_seconds: String,
    pub experience_gained: String,
    pub experience_lost: String,
    pub sessions: Vec<Session>,
    pub drops: Vec<Drop>,
}
fn decimal_revision<S: serde::Serializer>(
    value: &u64,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}
fn counter(value: &str) -> Result<u64> {
    if value.is_empty()
        || value.len() > 19
        || (value.len() > 1 && value.starts_with('0'))
        || !value.bytes().all(|v| v.is_ascii_digit())
    {
        return Err(Error::Invalid);
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|v| *v <= i64::MAX as u64)
        .ok_or(Error::Invalid)
}
fn session_experience(value: &str) -> Result<u128> {
    let amount: u128 = value.parse().map_err(|_| Error::Invalid)?;
    if amount > (i64::MAX as u128) * 65536 || amount.to_string() != value {
        return Err(Error::Invalid);
    }
    Ok(amount)
}
fn build(account: Uuid, week: Week, mut data: Snapshot) -> Result<Report> {
    if data.account_id != account {
        return Err(Error::Denied);
    }
    if !data.complete
        || data.covered_start > week.start
        || data.covered_end < week.end
        || data.sessions.len() > 10000
        || data.drops.len() > 50000
    {
        return Err(Error::Unavailable);
    }
    let mut times = std::collections::HashMap::new();
    let mut duration = 0_u128;
    let mut gained = 0_u128;
    let mut lost = 0_u128;
    for session in &data.sessions {
        if session.id.get_version_num() != 7
            || session.character_id.get_version_num() != 7
            || session.character_revision == 0
            || times
                .insert(session.id, (session.started_at, session.ended_at))
                .is_some()
            || session.started_at < 0
            || session.ended_at < session.started_at
            || session.ended_at < week.start
            || session.ended_at >= week.end
            || session.duration_seconds > (session.ended_at - session.started_at) as u64
        {
            return Err(Error::Invalid);
        }
        duration += u128::from(session.duration_seconds);
        gained += session_experience(&session.experience_gained)?;
        lost += session_experience(&session.experience_lost)?;
    }
    let mut events = std::collections::BTreeSet::new();
    for drop in &data.drops {
        let &(start, end) = times.get(&drop.session_id).ok_or(Error::Invalid)?;
        if drop.event_id.get_version_num() != 7
            || !events.insert(drop.event_id)
            || drop.occurred_at < start
            || drop.occurred_at > end
            || counter(&drop.quantity)? == 0
            || !valid_key(&drop.item_key)
        {
            return Err(Error::Invalid);
        }
    }
    data.sessions.sort_by_key(|s| (s.ended_at, s.id));
    data.drops.sort_by_key(|d| (d.occurred_at, d.event_id));
    Ok(Report {
        schema_version: 1,
        week,
        session_count: data.sessions.len(),
        duration_seconds: duration.to_string(),
        experience_gained: gained.to_string(),
        experience_lost: lost.to_string(),
        sessions: data.sessions,
        drops: data.drops,
    })
}
fn valid_key(key: &str) -> bool {
    let Some((namespace, name)) = key.split_once(':') else {
        return false;
    };
    key.len() <= 512
        && !namespace.is_empty()
        && !name.is_empty()
        && namespace.as_bytes()[0].is_ascii_alphanumeric()
        && namespace
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_./-".contains(&c))
}

// The counters survive clears without keeping note bodies or deleted target IDs.
enum EditScope {
    WeeklyNote,
    ReportNote,
    Email,
}

impl EditScope {
    async fn advance(
        self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        revision: i64,
    ) -> Result<()> {
        if revision < 0 {
            return Err(Error::Invalid);
        }
        let query = match self {
            Self::WeeklyNote => {
                "UPDATE accounts SET pd_weekly_note_revision=pd_weekly_note_revision+1
                WHERE id=$1 AND pd_weekly_note_revision=$2
                AND status='active' AND email_verified_at IS NOT NULL"
            }
            Self::ReportNote => {
                "UPDATE accounts SET pd_report_note_revision=pd_report_note_revision+1
                WHERE id=$1 AND pd_report_note_revision=$2
                AND status='active' AND email_verified_at IS NOT NULL"
            }
            Self::Email => {
                "UPDATE accounts SET pd_report_email_revision=pd_report_email_revision+1
                WHERE id=$1 AND pd_report_email_revision=$2
                AND status='active' AND email_verified_at IS NOT NULL"
            }
        };
        if sqlx::query(query)
            .bind(account)
            .bind(revision)
            .execute(&mut **tx)
            .await?
            .rows_affected()
            == 1
        {
            return Ok(());
        }
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1
                           AND status='active' AND email_verified_at IS NOT NULL)",
        )
        .bind(account)
        .fetch_one(&mut **tx)
        .await?;
        Err(if active {
            Error::Conflict
        } else {
            Error::Denied
        })
    }
}

#[derive(Debug, Clone)]
pub struct Reports {
    pub pool: PgPool,
    pub source: Arc<dyn JournalSource>,
    pub flags: Flags,
}
impl Reports {
    pub fn with_session_source(
        pool: PgPool,
        flags: Flags,
        get: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let source = Arc::new(source::SessionSource {
            authority: crate::sessions::Settings::from_lookup(get).source,
        });
        Self {
            pool,
            source,
            flags,
        }
    }

    fn enabled(&self) -> Result<()> {
        if self.flags.enabled {
            Ok(())
        } else {
            Err(Error::Disabled)
        }
    }
    pub async fn weekly(&self, account: Uuid, start: i64, now: i64) -> Result<Report> {
        self.enabled()?;
        let week = Week::new(start, now)?;
        self.source
            .snapshot(account, week)
            .await
            .and_then(|data| build(account, week, data))
            .map_err(|error| match error {
                Error::Invalid => Error::Unavailable,
                other => other,
            })
    }
    pub async fn note(&self, account: Uuid, target: Target) -> Result<Option<String>> {
        Ok(self.note_editor(account, target).await?.1)
    }

    async fn note_editor(&self, account: Uuid, target: Target) -> Result<(i64, Option<String>)> {
        self.enabled()?;
        target.validate()?;
        let mut tx = self.pool.begin().await?;
        let since = self.source.authorize(&mut tx, account, target).await?;
        let (revision, body) = sqlx::query_as(
            "SELECT a.pd_report_note_revision,n.body FROM accounts a
             LEFT JOIN pd_report_notes n ON n.account_id=a.id AND n.target_kind=$2
               AND n.target_id=$3 AND n.updated_at >= $4
             WHERE a.id=$1",
        )
        .bind(account)
        .bind(target.kind())
        .bind(target.id)
        .bind(since)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        tx.commit().await?;
        Ok((note_form_revision(account, target, since, revision), body))
    }

    /// Empty text deletes a note. No markup is interpreted, no copied game text.
    pub async fn save_note(
        &self,
        account: Uuid,
        target: Target,
        revision: i64,
        body: &str,
    ) -> Result<()> {
        self.save_note_with_session(account, target, revision, body, None)
            .await
    }

    pub(super) async fn save_note_with_session(
        &self,
        account: Uuid,
        target: Target,
        revision: i64,
        body: &str,
        session_hash: Option<&[u8]>,
    ) -> Result<()> {
        self.enabled()?;
        target.validate()?;
        validate_note_body(body)?;
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let since = self.source.authorize(&mut tx, account, target).await?;
        if revision < 0 {
            return Err(Error::Invalid);
        }
        let revision = if session_hash.is_some() {
            let current = sqlx::query_scalar(
                "SELECT pd_report_note_revision FROM accounts
                 WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL AND NOT journal_opted_out",
            )
            .bind(account)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Denied)?;
            if revision != note_form_revision(account, target, since, current) {
                return Err(Error::Conflict);
            }
            current
        } else {
            revision
        };
        EditScope::ReportNote
            .advance(&mut tx, account, revision)
            .await?;
        if body.trim().is_empty() {
            sqlx::query("DELETE FROM pd_report_notes WHERE account_id=$1 AND target_kind=$2 AND target_id=$3")
                .bind(account).bind(target.kind()).bind(target.id).execute(&mut *tx).await?;
        } else {
            sqlx::query("INSERT INTO pd_report_notes(account_id,target_kind,target_id,body,updated_at) VALUES($1,$2,$3,$4,clock_timestamp()) ON CONFLICT(account_id,target_kind,target_id) DO UPDATE SET body=excluded.body,updated_at=excluded.updated_at")
                .bind(account).bind(target.kind()).bind(target.id).bind(body).execute(&mut *tx).await?;
        }
        if let Some(hash) = session_hash
            && !oteryn_db::live_browser_session(&mut tx, account, hash).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }
    async fn email_state(&self, account: Uuid) -> Result<EmailPreference> {
        let (enabled, revision, news_enabled, journal_opted_out) = sqlx::query_as(
            "SELECT COALESCE(r.email_enabled,false) AND NOT a.journal_opted_out,
                    a.pd_report_email_revision,
                    COALESCE(n.email_enabled,false), a.journal_opted_out
             FROM accounts a LEFT JOIN pd_report_preferences r ON r.account_id=a.id
             LEFT JOIN account_notification_prefs n ON n.account_id=a.id AND n.category='news'
             WHERE a.id=$1",
        )
        .bind(account)
        .fetch_one(&self.pool)
        .await?;
        Ok(EmailPreference {
            enabled,
            revision,
            news_enabled,
            journal_opted_out,
        })
    }

    pub async fn email_enabled(&self, account: Uuid) -> Result<bool> {
        Ok(self.email_state(account).await?.enabled)
    }

    pub async fn email_preference(
        &self,
        account: Uuid,
        revision: i64,
        enabled: bool,
    ) -> Result<()> {
        self.email_preference_with_session(account, revision, enabled, None)
            .await
    }

    /// Offer opt-in only while a configured worker advertises weekly delivery.
    pub(super) async fn can_opt_in(&self) -> Result<bool> {
        if !self.flags.email_delivery() {
            return Ok(false);
        }
        weekly::worker_ready(&self.pool).await
    }

    pub(super) async fn email_preference_with_session(
        &self,
        account: Uuid,
        revision: i64,
        enabled: bool,
        session_hash: Option<&[u8]>,
    ) -> Result<()> {
        if enabled && !self.can_opt_in().await? {
            return Err(Error::Disabled);
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        EditScope::Email.advance(&mut tx, account, revision).await?;
        if enabled
            && sqlx::query_scalar::<_, bool>("SELECT journal_opted_out FROM accounts WHERE id=$1")
                .bind(account)
                .fetch_one(&mut *tx)
                .await?
        {
            return Err(Error::Denied);
        }
        sqlx::query("INSERT INTO pd_report_preferences(account_id,email_enabled) VALUES($1,$2) ON CONFLICT(account_id) DO UPDATE SET email_enabled=$2,revision=pd_report_preferences.revision+1,updated_at=now()")
            .bind(account).bind(enabled).execute(&mut *tx).await?;
        if let Some(hash) = session_hash
            && !oteryn_db::live_browser_session(&mut tx, account, hash).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }
    /// T09 composition seam: caller supplies the authenticated owner. Reauthorize
    /// each target, omitting inaccessible historical annotations after a transfer.
    pub async fn export_notes(&self, account: Uuid) -> Result<Vec<Note>> {
        self.enabled()?;
        let mut tx = self.pool.begin().await?;
        let rows: Vec<(String, Uuid, String, OffsetDateTime)> = sqlx::query_as("SELECT target_kind,target_id,body,updated_at FROM pd_report_notes WHERE account_id=$1 ORDER BY target_kind,target_id LIMIT 10001")
            .bind(account).fetch_all(&mut *tx).await?;
        if rows.len() > 10000 {
            return Err(Error::Unavailable);
        }
        let mut result = Vec::new();
        for (kind, id, body, updated_at) in rows {
            let target = Target {
                kind: if kind == "session" {
                    TargetKind::Session
                } else {
                    TargetKind::Character
                },
                id,
            };
            match self.source.authorize(&mut tx, account, target).await {
                Ok(since) if updated_at >= since => result.push(Note { target, body }),
                Ok(_) | Err(Error::Denied) => {}
                Err(error) => return Err(error),
            }
        }
        tx.commit().await?;
        Ok(result)
    }
    /// Optional reference-only email. Both the report opt-in and T36's optional
    /// news email preference are required. Queue carries no gameplay or note data.
    /// T36 rechecks account state and preference at delivery. Retries deduplicate.
    pub async fn email_week(
        &self,
        account: Uuid,
        start: i64,
        now: i64,
        locale: render::Locale,
        notify: &oteryn_notify::Notifications,
    ) -> Result<bool> {
        if !self.flags.weekly_email {
            return Err(Error::Disabled);
        }
        self.weekly(account, start, now).await?;
        // The account adapter may use this same pool. Prepare before reserving
        // a connection, then lock and revalidate the database identity below.
        let prepared = notify
            .accounts
            .active_verified(account)
            .await
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Denied)?;
        let mut tx = self.pool.begin().await?;
        let current: Option<(String, String)> = sqlx::query_as("SELECT email,locale FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL AND NOT journal_opted_out FOR SHARE")
            .bind(account).fetch_optional(&mut *tx).await?;
        let locale_code = match prepared.locale {
            oteryn_notify::Locale::Pl => "pl",
            oteryn_notify::Locale::En => "en",
        };
        if current
            .as_ref()
            .is_none_or(|(email, locale)| email != &prepared.email || locale != locale_code)
        {
            return Err(Error::Denied);
        }
        let prepared_notify = oteryn_notify::Notifications {
            pool: notify.pool.clone(),
            accounts: Arc::new(PreparedNotificationAccount {
                id: account,
                state: prepared,
            }),
            unsubscribe: notify.unsubscribe.clone(),
        };
        let enabled: Option<bool> = sqlx::query_scalar(
            "SELECT email_enabled FROM pd_report_preferences WHERE account_id=$1 FOR UPDATE",
        )
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?;
        if enabled != Some(true) {
            return Ok(false);
        }
        let pref: Option<bool> = sqlx::query_scalar("SELECT email_enabled FROM account_notification_prefs WHERE account_id=$1 AND category='news' FOR UPDATE")
            .bind(account).fetch_optional(&mut *tx).await?;
        if pref != Some(true) {
            return Ok(false);
        }
        let inserted = sqlx::query("INSERT INTO pd_report_deliveries(account_id,week_start) VALUES($1,$2) ON CONFLICT DO NOTHING")
            .bind(account).bind(start).execute(&mut *tx).await?.rows_affected();
        if inserted == 0 {
            return Ok(false);
        }
        let template = oteryn_notify::EmailTemplate::News {
            title: render::message(locale, "title")?,
            body: format!(
                "{} /{}/account/journal/reports?week={start}",
                render::message(locale, "email")?,
                locale.code()
            ),
        };
        if prepared_notify
            .enqueue(&mut tx, account, &template)
            .await
            .map_err(|_| Error::Unavailable)?
            .is_none()
        {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }
}
// Include the target and authorization cut in the browser's edit revision.
fn note_form_revision(account: Uuid, target: Target, since: OffsetDateTime, revision: i64) -> i64 {
    let digest = Sha256::new()
        .chain_update(account.as_bytes())
        .chain_update(target.id.as_bytes())
        .chain_update(target.kind().as_bytes())
        .chain_update(since.unix_timestamp_nanos().to_be_bytes())
        .chain_update(revision.to_be_bytes())
        .finalize();
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(bytes) & i64::MAX
}

fn validate_note_body(body: &str) -> Result<()> {
    if body.len() > 4000
        || body
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct Note {
    pub target: Target,
    pub body: String,
}

pub use render::Locale;

/// RFC 4180 CSV. Every field is quoted, formula-leading cells are neutralized.
pub fn csv(report: &Report, drops: bool) -> String {
    fn row(out: &mut String, fields: &[String]) {
        let cells: Vec<String> = fields
            .iter()
            .map(|value| {
                let prefixed = if value.trim_start().starts_with(['=', '+', '-', '@']) {
                    format!("'{value}")
                } else {
                    value.clone()
                };
                format!("\"{}\"", prefixed.replace('"', "\"\""))
            })
            .collect();
        out.push_str(&cells.join(","));
        out.push_str("\r\n");
    }
    let mut out = String::new();
    if drops {
        row(
            &mut out,
            &[
                "event_id",
                "session_id",
                "occurred_at",
                "item_key",
                "quantity",
            ]
            .map(str::to_owned),
        );
        for d in &report.drops {
            row(
                &mut out,
                &[
                    d.event_id.to_string(),
                    d.session_id.to_string(),
                    d.occurred_at.to_string(),
                    d.item_key.clone(),
                    d.quantity.clone(),
                ],
            );
        }
    } else {
        row(
            &mut out,
            &[
                "session_id",
                "character_id",
                "character_revision",
                "started_at",
                "ended_at",
                "duration_seconds",
                "experience_gained",
                "experience_lost",
            ]
            .map(str::to_owned),
        );
        for s in &report.sessions {
            row(
                &mut out,
                &[
                    s.id.to_string(),
                    s.character_id.to_string(),
                    s.character_revision.to_string(),
                    s.started_at.to_string(),
                    s.ended_at.to_string(),
                    s.duration_seconds.to_string(),
                    s.experience_gained.clone(),
                    s.experience_lost.clone(),
                ],
            );
        }
    }
    out
}

#[cfg(test)]
#[path = "reports_tests.rs"]
mod tests;

/// Immutable account preparation, used only while its database row is locked
/// and revalidated by email_week. It never performs another pool acquisition.
#[derive(Debug)]
struct PreparedNotificationAccount {
    id: Uuid,
    state: oteryn_notify::Account,
}
impl oteryn_notify::AccountState for PreparedNotificationAccount {
    fn active_verified(
        &self,
        account: Uuid,
    ) -> oteryn_notify::NotifyFuture<'_, Option<oteryn_notify::Account>> {
        Box::pin(async move { Ok((account == self.id).then(|| self.state.clone())) })
    }
}
