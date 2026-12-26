//! Staff support boundary. T33c/T34b supply the authoritative storage adapter.
//!
//! No support schema is duplicated here. Adapters must lock the domain row, validate
//! its version and transition, persist the change and enqueue public notifications
//! in the supplied transaction. Internal notes must never enqueue a notification.
use crate::{
    audit::{self, AuditContext, Entry},
    rbac::{AccountStateReader, Authorizer, CheckContext, Permission},
};
use oteryn_web::session::SessionMutationDeadline;
use serde::Deserialize;
use sqlx::{PgPool, Postgres, Transaction};
use std::{future::Future, num::NonZeroU16, pin::Pin};
use uuid::Uuid;

const MAX_SANCTION_DURATION_HOURS: i64 = 8760;
const SECONDS_PER_HOUR: i64 = 3600;

/// Duration of a temporary staff sanction after resolving its effective times.
pub fn valid_sanction_duration(seconds: i64) -> bool {
    (SECONDS_PER_HOUR..=MAX_SANCTION_DURATION_HOURS * SECONDS_PER_HOUR).contains(&seconds)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Tickets,
    Reports,
    Enforcement,
}
impl Area {
    pub(crate) fn permissions(self) -> &'static [Permission] {
        match self {
            Self::Tickets => &[Permission::ManageSupportTickets],
            Self::Reports => &[
                Permission::ReviewSupportReports,
                Permission::ManageSupportReports,
            ],
            Self::Enforcement => &[Permission::ManageSupportEnforcement],
        }
    }

    /// Check an area grant after locking the resources and authorizing panel access.
    pub async fn check_in<A: AccountStateReader>(
        self,
        tx: &mut Transaction<'_, Postgres>,
        auth: &Authorizer<A>,
        context: CheckContext,
    ) -> Result<(), Error> {
        for &permission in self.permissions() {
            match auth.check_in(tx, context, permission).await {
                Err(crate::rbac::Error::Denied) => continue,
                result => return result.map_err(authorization_error),
            }
        }
        Err(Error::Denied)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum GameSanctionProfile {
    Mute,
    Jail,
}

impl GameSanctionProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mute => "MUTE",
            Self::Jail => "JAIL",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameSanction {
    pub profile: GameSanctionProfile,
    pub target: Uuid,
    pub character: Uuid,
    #[serde(deserialize_with = "form_reason_code")]
    pub reason_code: NonZeroU16,
    pub public_reason: String,
    pub moderator_notes: String,
    #[serde(deserialize_with = "form_integer")]
    pub effective_at: i64,
    #[serde(deserialize_with = "form_integer")]
    pub expires_at: i64,
}

impl GameSanction {
    fn valid(&self) -> bool {
        const MAX_EPOCH_SECONDS: i64 = 253_402_300_799;
        let reason = self.public_reason.trim();
        game_id(self.target)
            && game_id(self.character)
            && (1..=120).contains(&reason.len())
            && !self.public_reason.chars().any(char::is_control)
            && text(&self.moderator_notes, 8000, false)
            && self.effective_at > 0
            && self.expires_at > self.effective_at
            && self.expires_at <= MAX_EPOCH_SECONDS
    }
}

fn game_id(id: Uuid) -> bool {
    id.get_version() == Some(uuid::Version::SortRand) && id.get_variant() == uuid::Variant::RFC4122
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    TicketPriority {
        priority: String,
    },
    AssignTicket {
        #[serde(default, deserialize_with = "form_optional_uuid")]
        assignee: Option<Uuid>,
    },
    VerifyReportTarget {
        target: Uuid,
    },
    LinkSanction {
        sanction: Uuid,
        public_outcome: String,
    },
    ApplySanction {
        target: Uuid,
        category: String,
        public_reason: String,
        moderator_notes: String,
        #[serde(deserialize_with = "form_integer")]
        duration_hours: i64,
    },
    RevokeSanction {
        public_reason: String,
    },
    Reply {
        body: String,
        #[serde(default, deserialize_with = "form_bool")]
        internal: bool,
    },
    TicketStatus {
        status: String,
    },
    Moderate {
        status: String,
        public_outcome: String,
        #[serde(default)]
        moderator_notes: String,
        #[serde(default, deserialize_with = "form_bool")]
        clear_moderator_notes: bool,
    },
    Sanction {
        #[serde(default, deserialize_with = "form_bool")]
        create: bool,
        status: String,
        target: Uuid,
        category: String,
        public_reason: String,
        moderator_notes: String,
        #[serde(deserialize_with = "form_integer")]
        effective_at: i64,
        #[serde(deserialize_with = "form_optional_expiry")]
        expires_at: Option<i64>,
    },
    CharacterSanction {
        #[serde(default, deserialize_with = "form_bool")]
        create: bool,
        status: String,
        target: Uuid,
        character_id: Uuid,
        profile: EnforcementProfile,
        #[serde(default, deserialize_with = "form_character_reason_code")]
        reason_code: Option<NonZeroU16>,
        public_reason: String,
        moderator_notes: String,
        #[serde(deserialize_with = "form_integer")]
        effective_at: i64,
        #[serde(deserialize_with = "form_integer")]
        expires_at: i64,
    },
    RevokeCharacterSanction,
    ApproveSanction,
    WithdrawSanction,
    IssueGameSanction(GameSanction),
    Appeal {
        appeal_status: String,
        appeal_outcome: String,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("unavailable")]
    Unavailable,
    #[error("denied")]
    Denied,
    #[error("not found")]
    NotFound,
    #[error("invalid input")]
    Invalid,
    #[error("conflict")]
    Conflict,
    #[error("ticket version mismatch")]
    StaleTicketVersion,
    #[error("ticket state blocks the action")]
    TicketStateConflict,
}
impl Command {
    pub fn area(&self) -> Area {
        match self {
            Self::Reply { .. }
            | Self::TicketStatus { .. }
            | Self::TicketPriority { .. }
            | Self::AssignTicket { .. } => Area::Tickets,
            Self::Moderate { .. } | Self::VerifyReportTarget { .. } | Self::LinkSanction { .. } => {
                Area::Reports
            }
            Self::Sanction { .. }
            | Self::ApplySanction { .. }
            | Self::RevokeSanction { .. }
            | Self::ApproveSanction
            | Self::WithdrawSanction
            | Self::IssueGameSanction(_)
            | Self::CharacterSanction { .. }
            | Self::RevokeCharacterSanction
            | Self::Appeal { .. } => Area::Enforcement,
        }
    }
    pub fn permissions(&self) -> &[Permission] {
        match self {
            Self::Moderate { .. } => &[Permission::Access],
            Self::LinkSanction { .. } => &[
                Permission::Access,
                Permission::ManageSupportReports,
                Permission::ManageSupportEnforcement,
            ],
            _ => match self.area() {
                Area::Tickets => &[Permission::Access, Permission::ManageSupportTickets],
                Area::Reports => &[Permission::Access, Permission::ManageSupportReports],
                Area::Enforcement => &[Permission::Access, Permission::ManageSupportEnforcement],
            },
        }
    }
    /// Report status review accepts either report grant. Target verification and
    /// sanction linking retain their separate, mandatory mutation permissions.
    pub async fn check_report_review_in<A: AccountStateReader>(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        auth: &Authorizer<A>,
        context: CheckContext,
    ) -> Result<(), Error> {
        if matches!(self, Self::Moderate { .. }) {
            Area::Reports.check_in(tx, auth, context).await?;
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), Error> {
        let valid = match self {
            Self::TicketPriority { priority } => PRIORITIES.contains(&priority.as_str()),
            Self::AssignTicket { assignee } => assignee.is_none_or(|id| !id.is_nil()),
            Self::VerifyReportTarget { target } => !target.is_nil(),
            Self::LinkSanction {
                sanction,
                public_outcome,
            } => !sanction.is_nil() && text(public_outcome, 4000, true),
            Self::ApplySanction {
                target,
                category,
                public_reason,
                moderator_notes,
                duration_hours,
            } => {
                !target.is_nil()
                    && matches!(category.as_str(), "warning" | "restriction" | "suspension")
                    && text(public_reason, 4000, true)
                    && text(moderator_notes, 8000, false)
                    && (1..=MAX_SANCTION_DURATION_HOURS).contains(duration_hours)
            }
            Self::RevokeSanction { public_reason } => text(public_reason, 4000, true),
            Self::Reply { body, .. } => text(body, 8000, true),
            Self::TicketStatus { status } => ticket_status(status),
            Self::Moderate {
                status,
                public_outcome,
                moderator_notes,
                clear_moderator_notes,
            } => {
                let closing = status == "closed";
                matches!(
                    status.as_str(),
                    "submitted" | "reviewing" | "actioned" | "rejected" | "closed"
                ) && text(
                    public_outcome,
                    4000,
                    matches!(status.as_str(), "actioned" | "rejected" | "closed"),
                ) && text(moderator_notes, 8000, false)
                    && (!matches!(status.as_str(), "actioned" | "rejected")
                        || moderator_notes.is_empty()
                        || !moderator_notes.trim().is_empty())
                    && (!clear_moderator_notes || (closing && moderator_notes.trim().is_empty()))
            }
            Self::Sanction {
                status,
                target,
                category,
                public_reason,
                moderator_notes,
                effective_at,
                expires_at,
                ..
            } => {
                matches!(status.as_str(), "active" | "expired" | "revoked")
                    && !target.is_nil()
                    && matches!(category.as_str(), "warning" | "restriction" | "suspension")
                    && text(public_reason, 4000, true)
                    && text(moderator_notes, 8000, false)
                    && *effective_at > 0
                    && expires_at.is_none_or(|expiry| expiry > *effective_at)
            }
            Self::CharacterSanction {
                create,
                status,
                target,
                character_id,
                reason_code,
                public_reason,
                moderator_notes,
                effective_at,
                expires_at,
                ..
            } => {
                let action_valid = if *create {
                    status == "active" && reason_code.is_some()
                } else {
                    matches!(status.as_str(), "active" | "revoked") && reason_code.is_none()
                };
                action_valid
                    && uuid_v7(*target)
                    && uuid_v7(*character_id)
                    && (1..=120).contains(&public_reason.trim().len())
                    && !public_reason.chars().any(char::is_control)
                    && text(moderator_notes, 8000, false)
                    && *effective_at > 0
                    && expires_at > effective_at
                    && time::OffsetDateTime::from_unix_timestamp(*expires_at).is_ok()
            }
            Self::ApproveSanction | Self::WithdrawSanction | Self::RevokeCharacterSanction => true,
            Self::IssueGameSanction(sanction) => sanction.valid(),
            Self::Appeal {
                appeal_status,
                appeal_outcome,
            } => {
                matches!(
                    appeal_status.as_str(),
                    "reviewing" | "accepted" | "rejected"
                ) && text(
                    appeal_outcome,
                    MAX_APPEAL_OUTCOME_LENGTH,
                    appeal_status != "reviewing",
                )
            }
        };
        if valid { Ok(()) } else { Err(Error::Invalid) }
    }
    /// Called against the locked authoritative row, never a browser-supplied state.
    pub fn transition(&self, current: &str) -> Result<(), Error> {
        self.validate()?;
        let valid = match self {
            Self::VerifyReportTarget { .. } | Self::LinkSanction { .. } => {
                matches!(current, "submitted" | "reviewing")
            }
            Self::ApplySanction { .. } => current == "active",
            Self::RevokeSanction { .. } => current == "active",
            Self::Reply { .. } | Self::TicketPriority { .. } | Self::AssignTicket { .. } => {
                matches!(current, "open" | "waiting_staff" | "waiting_user")
            }
            Self::TicketStatus { .. } => ticket_status(current),
            Self::Moderate { status, .. } => {
                report_status_choices(current).contains(&status.as_str())
            }
            Self::Sanction { create: true, .. } | Self::CharacterSanction { create: true, .. } => {
                current == "absent"
            }
            Self::Sanction { .. } | Self::CharacterSanction { .. } => {
                matches!(current, "active" | "expired" | "revoked")
            }
            Self::RevokeCharacterSanction => matches!(current, "active" | "expired"),
            Self::ApproveSanction | Self::WithdrawSanction => current == "pending",
            Self::IssueGameSanction(_) => current == "absent",
            Self::Appeal { .. } => matches!(current, "requested" | "reviewing"),
        };
        if valid { Ok(()) } else { Err(Error::Conflict) }
    }
    fn audit_action(&self) -> Option<&'static str> {
        Some(match self {
            Self::TicketPriority { .. } => "support.ticket_priority_changed",
            Self::AssignTicket { .. } => "support.ticket_assigned",
            Self::VerifyReportTarget { .. } => "support.report_target_verified",
            Self::LinkSanction { .. } => "support.report_sanction_linked",
            Self::ApplySanction { .. } => "support.enforcement_sanction_applied",
            Self::RevokeSanction { .. } => "support.enforcement_sanction_revoked",
            Self::Reply { internal: true, .. } => "support.ticket_internal_note_added",
            Self::Reply { .. } => "support.ticket_replied",
            Self::TicketStatus { .. } => "support.ticket_status_changed",
            Self::Moderate { .. } => "support.report_status_changed",
            Self::Sanction { create: true, .. } => "support.enforcement_created",
            Self::Sanction { .. }
            | Self::CharacterSanction { create: false, .. }
            | Self::RevokeCharacterSanction => "support.enforcement_updated",
            Self::ApproveSanction => "support.enforcement_approved",
            Self::WithdrawSanction => "support.enforcement_withdrawn",
            Self::IssueGameSanction(_) | Self::CharacterSanction { create: true, .. } => {
                return None;
            }
            Self::Appeal { .. } => "support.enforcement_appeal_updated",
        })
    }
}
fn report_status_choices(current: &str) -> &'static [&'static str] {
    match current {
        "submitted" => &["submitted", "reviewing", "actioned", "rejected"],
        "reviewing" => &["reviewing", "actioned", "rejected"],
        "actioned" | "rejected" => &["closed"],
        _ => &[],
    }
}
fn uuid_v7(id: Uuid) -> bool {
    id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122
}

fn text(value: &str, max: usize, required: bool) -> bool {
    (!required || !value.trim().is_empty()) && value.chars().count() <= max && !value.contains('\0')
}
/// Browser staff reasons are validated after trimming and kept separate from audit snapshots.
pub fn valid_staff_reason(reason: &str) -> bool {
    let reason = reason.trim();
    reason.chars().count() >= 8 && text(reason, 500, false)
}

const TICKET_STATUSES: &[&str] = &[
    "open",
    "waiting_staff",
    "waiting_user",
    "resolved",
    "closed",
];
const TICKET_CATEGORIES: &[&str] = &["account", "character", "technical", "payment", "other"];

fn ticket_status(value: &str) -> bool {
    TICKET_STATUSES.contains(&value)
}

pub const PRIORITIES: &[&str] = &["low", "normal", "high", "urgent"];

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct TicketFilter {
    pub priority: String,
    pub assignee: String,
    pub age: String,
    pub q: String,
    pub status: String,
    pub category: String,
}
impl TicketFilter {
    fn is_empty(&self) -> bool {
        [
            &self.status,
            &self.category,
            &self.priority,
            &self.assignee,
            &self.age,
            &self.q,
        ]
        .iter()
        .all(|v| v.is_empty())
    }
    pub fn valid(&self) -> bool {
        (self.priority.is_empty() || PRIORITIES.contains(&self.priority.as_str()))
            && (self.assignee.is_empty()
                || self.assignee == "unassigned"
                || self.assignee.parse::<Uuid>().is_ok())
            && self.age.len() <= 4
            && (self.age.is_empty() || self.age.parse::<u16>().is_ok_and(|v| v <= 3650))
            && self.q.chars().count() <= 120
            && !self.q.chars().any(char::is_control)
            && (self.status.is_empty() || ticket_status(&self.status))
            && (self.category.is_empty() || TICKET_CATEGORIES.contains(&self.category.as_str()))
    }
}

#[derive(Debug, Default)]
pub struct Details {
    pub priority: Option<String>,
    pub assigned_to: Option<Uuid>,
    pub linked_sanction: Option<Uuid>,
    pub player_report: bool,
    pub verified_target: Option<Uuid>,
}

/// Public display fields only. Private messages are provided solely to this guarded
/// staff surface; there is deliberately no player serialization implementation.
#[derive(Debug, Clone)]
pub struct Record {
    pub id: Uuid,
    pub version: i64,
    pub title: String,
    pub status: String,
    pub appeal_status: Option<String>,
    pub messages: Vec<Message>,
    pub next_message: Option<Uuid>,
    pub forum_post: Option<Uuid>,
    pub report: Option<ReportDetails>,
    pub enforcement: Option<EnforcementDetails>,
}
#[derive(Debug, Clone)]
pub struct ReportDetails {
    pub category: String,
    pub map_publication: Option<Uuid>,
}
#[derive(Debug, Clone)]
pub struct EnforcementDetails {
    pub account_sanction: bool,
    pub target: Uuid,
    pub category: String,
    pub effective_at: i64,
    pub expires_at: Option<i64>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum EnforcementProfile {
    Mute,
    Jail,
}
impl EnforcementProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mute => "MUTE",
            Self::Jail => "JAIL",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CharacterEnforcement {
    pub staff_editable: bool,
    pub character_id: Uuid,
    pub profile: EnforcementProfile,
    pub outcome: EnforcementOutcome,
    pub confirmed: crate::console::enforcement::StateLabel,
    /// Acceptance prerequisites of a console-issued Game restriction.
    pub game_appeal: Option<GameAppeal>,
}

/// Whether staff can accept the appeal of a Game-issued restriction now.
/// Platform-issued restrictions keep their existing staff appeal rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameAppeal {
    Ready,
    ProfileDisabled,
    AwaitingResult,
}

#[derive(Debug, Clone)]
pub enum EnforcementOutcome {
    PlatformLocal,
    Pending,
    StoredResult(StoredEnforcementResult),
}

/// Evidence from the latest persisted, validated receipt for the current operation.
#[derive(Debug, Clone)]
pub struct StoredEnforcementResult {
    pub receipt_revision: std::num::NonZeroU16,
    pub result_digest: [u8; 32],
    pub state: EnforcementResultState,
}

#[derive(Debug, Clone, Copy)]
pub enum EnforcementResultState {
    AcceptedPending,
    Applied,
    Replaced,
    Revoked,
    Expired,
    Rejected,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: Option<Uuid>,
    pub body: String,
    pub internal: bool,
}

/// Opt-in support producer for the accepted MUTE/JAIL profiles. Implementations
/// derive capabilities from the enforcement settings. Issuance verifies current
/// character ownership and stores the sanction, N009 revision, audit event and
/// command in the caller's transaction. The request key deduplicates submissions.
/// The producer assigns the sanction stream, revision, audit and operation IDs.
pub trait GameSanctionIssuer: Send + Sync {
    fn profiles(&self) -> &[GameSanctionProfile];

    fn issue<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        context: CheckContext,
        request_key: Uuid,
        sanction: &'a GameSanction,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;
}

pub trait Backend: Clone + Send + Sync + 'static {
    /// Retained decisions use a version-bound, revoke-only form. The writer
    /// reads the terms from the authoritative decision.
    fn retained_character_revocation(&self) -> bool {
        false
    }

    fn game_sanction_issuer(&self) -> Option<&dyn GameSanctionIssuer> {
        None
    }

    /// Whether the backend can create a decision from a legacy character sanction form.
    fn character_sanction_creation(&self) -> bool {
        false
    }

    /// Acquire domain account locks before the RBAC fence and its actor SHARE lock.
    /// For game issuance the ID is a submission key, and the command names the target.
    fn prepare(
        &self,
        _tx: &mut Transaction<'_, Postgres>,
        _context: CheckContext,
        _id: Uuid,
        _command: &Command,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        async { Ok(()) }
    }

    fn list(
        &self,
        area: Area,
        page: u32,
    ) -> impl Future<Output = Result<Vec<Record>, Error>> + Send;
    fn list_filtered(
        &self,
        area: Area,
        page: u32,
        filter: &TicketFilter,
    ) -> impl Future<Output = Result<Vec<Record>, Error>> + Send {
        async move {
            if !filter.is_empty() {
                return Err(Error::Unavailable);
            }
            self.list(area, page).await
        }
    }
    fn details(
        &self,
        _area: Area,
        _record: &Record,
    ) -> impl Future<Output = Result<Details, Error>> + Send {
        async { Ok(Details::default()) }
    }
    fn load(
        &self,
        area: Area,
        id: Uuid,
        after: Option<Uuid>,
    ) -> impl Future<Output = Result<Record, Error>> + Send;
    /// Read character details and Game outcome for the same decision snapshot as
    /// the record. Return character details for every typed decision, even when
    /// it stayed Platform-local. Only use results stored for the current, digest-matched command.
    fn load_enforcement(
        &self,
        id: Uuid,
        after: Option<Uuid>,
    ) -> impl Future<Output = Result<(Record, Option<CharacterEnforcement>), Error>> + Send {
        async move { Ok((self.load(Area::Enforcement, id, after).await?, None)) }
    }

    /// Creation requires an absent ID and an active authoritative target account.
    /// Character sanctions also require authoritative character ownership. Updates
    /// cannot change the account, character or profile. Mint Game identities server-side.
    /// Must reject stale versions; accepted appeals revoke the sanction atomically.
    /// Return redacted before/after metadata; never return message bodies in audit data.
    fn apply(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        id: Uuid,
        version: i64,
        command: &Command,
    ) -> impl Future<Output = Result<(serde_json::Value, serde_json::Value), Error>> + Send;
}
#[derive(Debug, Clone)]
pub struct PendingSupport;
impl Backend for PendingSupport {
    async fn list(&self, _: Area, _: u32) -> Result<Vec<Record>, Error> {
        Err(Error::Unavailable)
    }
    async fn load(&self, _: Area, _: Uuid, _: Option<Uuid>) -> Result<Record, Error> {
        Err(Error::Unavailable)
    }
    async fn apply(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: CheckContext,
        _: Uuid,
        _: i64,
        _: &Command,
    ) -> Result<(serde_json::Value, serde_json::Value), Error> {
        Err(Error::Unavailable)
    }
}
fn authorization_error(error: crate::rbac::Error) -> Error {
    match error {
        crate::rbac::Error::Storage(_) => Error::Unavailable,
        _ => Error::Denied,
    }
}

/// Authorization is rechecked while holding the role-writer lock. Domain writes and
/// audit commit together; an unavailable dependency cannot produce a success.
pub async fn execute<A: AccountStateReader, B: Backend>(
    pool: &PgPool,
    auth: &Authorizer<A>,
    backend: &B,
    context: CheckContext,
    id: Uuid,
    version: i64,
    command: &Command,
) -> Result<(), Error> {
    execute_with_deadline(
        pool,
        auth,
        backend,
        context,
        (id, version),
        command,
        (None, None),
    )
    .await
}

async fn execute_with_deadline<A: AccountStateReader, B: Backend>(
    pool: &PgPool,
    auth: &Authorizer<A>,
    backend: &B,
    context: CheckContext,
    target: (Uuid, i64),
    command: &Command,
    (deadline, reason): (Option<&SessionMutationDeadline>, Option<&str>),
) -> Result<(), Error> {
    let (id, version) = target;
    if id.is_nil()
        || version < 1
        || (matches!(
            command,
            Command::Sanction { create: true, .. }
                | Command::ApplySanction { .. }
                | Command::CharacterSanction { create: true, .. }
        ) && version != 1)
        || (matches!(
            command,
            Command::CharacterSanction { .. } | Command::RevokeCharacterSanction
        ) && !uuid_v7(id))
        || (matches!(command, Command::IssueGameSanction(_)) && (version != 1 || !game_id(id)))
    {
        return Err(Error::Invalid);
    }
    command.validate()?;
    if !context.require_staff_mfa || !context.mfa_verified {
        return Err(Error::Denied);
    }
    let permissions = command.permissions();
    crate::web::read_request(deadline, async {
        for &permission in permissions {
            auth.check(context, permission)
                .await
                .map_err(authorization_error)?;
        }
        if matches!(command, Command::Moderate { .. }) {
            auth.check_any(context, Area::Reports.permissions())
                .await
                .map_err(authorization_error)?;
        }
        Ok::<(), Error>(())
    })
    .await
    .map_err(|_| Error::Unavailable)??;
    let issuance = if let Command::IssueGameSanction(sanction) = command {
        let issuer = backend
            .game_sanction_issuer()
            .filter(|issuer| issuer.profiles().contains(&sanction.profile))
            .ok_or(Error::NotFound)?;
        Some((issuer, sanction))
    } else {
        None
    };
    // Preparation precedes the RBAC fence, but retains its bounded lock waits.
    let mut tx = match deadline {
        Some(deadline) => deadline.begin(pool).await,
        None => pool.begin().await,
    }
    .map_err(|_| Error::Unavailable)?;
    crate::rbac::mutation_budget(&mut tx)
        .await
        .map_err(|_| Error::Unavailable)?;
    backend.prepare(&mut tx, context, id, command).await?;
    crate::rbac::authorize_mutation(&mut tx, &[context.account], auth, context, permissions)
        .await
        .map_err(authorization_error)?;
    command
        .check_report_review_in(&mut tx, auth, context)
        .await?;
    if let Command::AssignTicket {
        assignee: Some(assignee),
    } = command
    {
        for &permission in permissions {
            auth.check_subject_in(&mut tx, *assignee, permission)
                .await
                .map_err(authorization_error)?;
        }
    }
    if let Some((issuer, sanction)) = issuance {
        issuer.issue(&mut tx, context, id, sanction).await?;
    } else {
        let (before, after) = backend
            .apply(&mut tx, context, id, version, command)
            .await?;
        if let Some(action) = command.audit_action() {
            audit::append_with_reason(
                &mut tx,
                Entry {
                    context: AuditContext {
                        actor: Some(context.account),
                        request_id: Uuid::now_v7(),
                    },
                    action,
                    target: &id.to_string(),
                    before,
                    after,
                },
                reason,
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        }
    }
    let expiry = crate::rbac::SessionExpiry::capture(&mut tx, context)
        .await
        .map_err(commit_authorization_error)?;
    expiry
        .arm_commit(&mut tx, deadline.is_some())
        .await
        .map_err(commit_authorization_error)?;
    tx.commit().await.map_err(|_| Error::Unavailable)
}

fn commit_authorization_error(error: crate::rbac::Error) -> Error {
    match error {
        crate::rbac::Error::Storage(_) => Error::Unavailable,
        _ => Error::Denied,
    }
}

#[cfg(test)]
#[path = "support_tests.rs"]
mod tests;
#[path = "support_web.rs"]
pub mod web;

fn form_bool<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Bool(bool),
        Text(String),
    }
    match Value::deserialize(deserializer)? {
        Value::Bool(value) => Ok(value),
        Value::Text(value) => match value.as_str() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(serde::de::Error::custom("invalid boolean")),
        },
    }
}
#[derive(Deserialize)]
#[serde(untagged)]
enum FormInteger {
    Integer(i64),
    Text(String),
}

impl FormInteger {
    fn parse<E: serde::de::Error>(self) -> Result<i64, E> {
        match self {
            Self::Integer(value) => Ok(value),
            Self::Text(value) => value.parse().map_err(E::custom),
        }
    }
}

fn form_integer<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    FormInteger::deserialize(d)?.parse()
}

fn form_character_reason_code<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<NonZeroU16>, D::Error> {
    form_reason_code(deserializer).map(Some)
}

fn form_reason_code<'de, D: serde::Deserializer<'de>>(d: D) -> Result<NonZeroU16, D::Error> {
    u16::try_from(form_integer(d)?)
        .ok()
        .and_then(NonZeroU16::new)
        .ok_or_else(|| serde::de::Error::custom("invalid reason code"))
}

fn form_optional_expiry<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    match FormInteger::deserialize(d)? {
        FormInteger::Text(value) if value.trim().is_empty() => Ok(None),
        value => value.parse().map(Some),
    }
}

fn form_optional_uuid<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Uuid>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum FormUuid {
        Text(String),
        Null(()),
    }

    match FormUuid::deserialize(deserializer)? {
        FormUuid::Null(()) => Ok(None),
        FormUuid::Text(value) if value.is_empty() => Ok(None),
        FormUuid::Text(value) => value.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

const MAX_APPEAL_OUTCOME_LENGTH: usize = 4000;
