//! Combined Platform audit and verified Game ledger, joined visually by request id.
use super::access::{Backend, Console, Error, Page, language, tr};
use crate::rbac::{BuiltInRole, CheckContext, Permission};
use askama::Template;
use axum::{
    Extension,
    extract::{Query, State},
    http::header,
    response::{Html, IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::Value;
use sqlx::{PgPool, Postgres, QueryBuilder};
use std::{str::FromStr, sync::Arc};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use uuid::Uuid;

const PAGE_SIZE: usize = 100;
const TARGET: &str = "COALESCE(admin_control_target->>'character_id', admin_control_target->>'view', audit_log.target)";

#[derive(Debug, Clone, Copy)]
pub struct Cursor {
    created_at: OffsetDateTime,
    id: Uuid,
}

impl FromStr for Cursor {
    type Err = &'static str;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "Invalid audit cursor";
        if input.len() > 80 {
            return Err(INVALID);
        }
        let (timestamp, id) = input.split_once('~').ok_or(INVALID)?;
        Ok(Self {
            created_at: OffsetDateTime::parse(timestamp, &Rfc3339).map_err(|_| INVALID)?,
            id: id.parse().map_err(|_| INVALID)?,
        })
    }
}
impl Cursor {
    fn encode(self) -> Result<String, Error> {
        let timestamp = self
            .created_at
            .to_offset(UtcOffset::UTC)
            .format(&Rfc3339)
            .map_err(|_| Error::Unavailable)?;
        Ok(format!("{timestamp}~{}", self.id))
    }
}

#[derive(Debug, Clone)]
pub struct GameCursor {
    pub(super) day: OffsetDateTime,
    pub(super) peer: String,
}

impl FromStr for GameCursor {
    type Err = &'static str;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "Invalid Game audit cursor";
        let (day, peer) = input.split_once('~').ok_or(INVALID)?;
        let day = OffsetDateTime::from_unix_timestamp(day.parse().map_err(|_| INVALID)?)
            .map_err(|_| INVALID)?;
        if day.time() != time::Time::MIDNIGHT
            || peer.is_empty()
            || peer.len() > 512
            || peer.chars().any(char::is_control)
        {
            return Err(INVALID);
        }
        Ok(Self {
            day,
            peer: peer.to_owned(),
        })
    }
}

impl GameCursor {
    fn encode(&self) -> String {
        format!("{}~{}", self.day.unix_timestamp(), self.peer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Character,
    World,
}

impl FromStr for TargetKind {
    type Err = &'static str;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input {
            "character" => Ok(Self::Character),
            "world" => Ok(Self::World),
            _ => Err("Invalid Game audit target kind"),
        }
    }
}

impl TargetKind {
    fn form_value(self) -> &'static str {
        match self {
            Self::Character => "character",
            Self::World => "world",
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    pub lang: Option<String>,
    #[serde(default, deserialize_with = "optional")]
    pub request_id: Option<Uuid>,
    #[serde(default, deserialize_with = "optional")]
    pub admin: Option<Uuid>,
    #[serde(default, deserialize_with = "optional")]
    pub operation: Option<String>,
    #[serde(default, deserialize_with = "optional")]
    pub target: Option<String>,
    #[serde(default, deserialize_with = "optional")]
    pub before: Option<Cursor>,
    #[serde(default, deserialize_with = "optional")]
    pub game_after: Option<Uuid>,
    #[serde(default, deserialize_with = "optional")]
    pub game_before: Option<GameCursor>,
    #[serde(default, deserialize_with = "optional")]
    pub target_kind: Option<TargetKind>,
}
fn optional<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let value = Option::<String>::deserialize(deserializer)?;
    value
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().map_err(serde::de::Error::custom))
        .transpose()
}
impl Filter {
    pub fn validate(&self) -> Result<(), Error> {
        language(self.lang.as_deref())?;
        if [self.request_id, self.admin, self.game_after]
            .into_iter()
            .flatten()
            .any(|id| id.is_nil())
        {
            return Err(Error::BadInput);
        }
        for value in [&self.operation, &self.target].into_iter().flatten() {
            if value.trim().is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
                return Err(Error::BadInput);
            }
        }
        let today = OffsetDateTime::now_utc().replace_time(time::Time::MIDNIGHT);
        if self.game_after.is_some() && self.game_before.is_some()
            || self.game_before.as_ref().is_some_and(|cursor| {
                cursor.day > today || cursor.day < today - time::Duration::days(1)
            })
        {
            return Err(Error::BadInput);
        }
        Ok(())
    }

    pub(super) fn game_params(&self, day: OffsetDateTime) -> Result<Value, Error> {
        // A continuation uses the original query window across UTC midnight.
        let timestamp =
            |date: OffsetDateTime| date.format(&Rfc3339).map_err(|_| Error::Unavailable);
        let mut params = serde_json::json!({
            "limit": PAGE_SIZE,
            "admin_id": self.admin,
            "operation": self.operation,
            "from": timestamp(day - time::Duration::days(30))?,
            "to": timestamp(day + time::Duration::days(1))?
        });
        for (key, value) in [
            ("character_id", self.target_for(TargetKind::Character)),
            ("world_id", self.target_for(TargetKind::World)),
            (
                "cursor",
                self.game_before.as_ref().map(|cursor| cursor.peer.as_str()),
            ),
        ] {
            if let Some(value) = value {
                params[key] = Value::from(value);
            }
        }
        Ok(params)
    }

    pub(super) fn game_day(&self) -> OffsetDateTime {
        self.game_before.as_ref().map_or_else(
            || OffsetDateTime::now_utc().replace_time(time::Time::MIDNIGHT),
            |cursor| cursor.day,
        )
    }

    fn target_for(&self, kind: TargetKind) -> Option<&str> {
        (self.target_kind == Some(kind))
            .then_some(self.target.as_deref())
            .flatten()
    }

    fn has_local_game_filter(&self) -> bool {
        self.request_id.is_some() || (self.target.is_some() && self.target_kind.is_none())
    }
}

#[derive(Debug, Clone)]
pub struct LedgerSnapshot {
    pub query_id: Uuid,
    pub observed_at: String,
    pub partial: bool,
    pub next_cursor: Option<GameCursor>,
    pub rows: Vec<LedgerRow>,
}
#[derive(Debug, Clone)]
pub struct LedgerRow {
    pub request_id: Uuid,
    pub ledger_id: String,
    pub admin: String,
    pub operation: String,
    pub target: LedgerTarget,
    pub status: String,
    pub observed_at: String,
}
#[derive(Debug, Clone, Default)]
pub struct LedgerTarget {
    pub character: Option<String>,
    pub world: Option<String>,
    pub node: Option<String>,
    pub account: Option<String>,
}

impl LedgerTarget {
    pub(super) fn selected(&self, kind: Option<TargetKind>) -> Option<&str> {
        match kind {
            Some(TargetKind::Character) => self.character.as_deref(),
            Some(TargetKind::World) => self.world.as_deref(),
            None => self
                .character
                .as_deref()
                .or(self.world.as_deref())
                .or(self.node.as_deref())
                .or(self.account.as_deref()),
        }
    }

    fn matches(&self, filter: &Filter) -> bool {
        filter
            .target
            .as_deref()
            .is_none_or(|target| match filter.target_kind {
                Some(kind) => self.selected(Some(kind)) == Some(target),
                None => [&self.character, &self.world, &self.node, &self.account]
                    .into_iter()
                    .any(|value| value.as_deref() == Some(target)),
            })
    }
}

pub(crate) struct Rows {
    pub heading: String,
    pub count: String,
    pub entries: Vec<Entry>,
    pub next_query: Option<String>,
}

pub(crate) struct Entry {
    pub details: String,
    pub target: Option<String>,
    pub target_hidden: String,
    pub annotation: String,
    pub changes: Vec<Change>,
    pub timestamp: String,
    pub datetime: String,
}

#[derive(Template)]
#[template(path = "audit.html", config = "src/console/templates/askama.toml")]
struct AuditPage {
    page: Page,
    ledger_scope: Option<String>,
    game_filters: Option<GameFilters>,
    game_partial: Option<String>,
}

struct GameFilters {
    label: String,
    any: String,
    character: String,
    world: String,
    kind: Option<&'static str>,
}

#[derive(sqlx::FromRow)]
struct Event {
    id: Uuid,
    request_id: Uuid,
    admin: String,
    action: String,
    operation: String,
    target: Option<String>,
    created_at: OffsetDateTime,
    before: Value,
    after: Value,
    timed_out_without_result: bool,
}

impl Event {
    fn annotation(&self, lang: &str) -> String {
        match self.action.as_str() {
            _ if self.timed_out_without_result => {
                format!(" · {}", super::text(lang, "commands-timeout-unknown"))
            }
            "rbac.role.granted" | "rbac.role.revoked" => [&self.after, &self.before]
                .into_iter()
                .find_map(|snapshot| {
                    snapshot
                        .get("role")
                        .and_then(|role| Field::Role.value(role))
                })
                .map_or_else(String::new, |role| {
                    format!(" · {} {role}", tr(lang, "audit-field-role"))
                }),
            _ => String::new(),
        }
    }
}

async fn platform_rows(
    pool: &PgPool,
    filter: &Filter,
    lang: &str,
    binding_alerts: bool,
) -> Result<Rows, Error> {
    let mut query = QueryBuilder::<Postgres>::new(
        "SELECT id, request_id, COALESCE(actor::text, actor_source, '') AS admin,
                action, COALESCE(operation, action) AS operation, ",
    );
    query
        .push(
            "visible.target, created_at, before, after,
            COALESCE(action='admin.control.transition' AND EXISTS (
                SELECT 1 FROM admin_control_requests r WHERE r.request_id=audit_log.request_id
                  AND r.delivered_at IS NOT NULL AND r.expires_at <= statement_timestamp()
                  AND r.status=after->>'status' AND r.status IN ('expired','accepted','in_progress')
                  AND (r.status<>'expired' OR before->>'status'='delivered')
                  AND NOT EXISTS (SELECT 1 FROM admin_control_results result
                                  WHERE result.request_id=r.request_id
                                    AND result.status IN ('succeeded','failed','rejected','expired','cancelled'))
            ), false)
                AS timed_out_without_result
            FROM audit_log CROSS JOIN LATERAL (VALUES (CASE WHEN action = ANY(",
        )
        .push_bind(EDITORIAL_PAGE_ACTIONS)
        .push(") AND NOT (")
        .push(TARGET)
        .push(" = ANY(")
        .push_bind(LEGAL_PAGE_TARGETS)
        .push(")) THEN NULL WHEN action = 'admin.access.denied' AND starts_with(")
        .push(TARGET)
        .push(", ")
        .push_bind(crate::audit::EDITORIAL_PAGE_PATH_PREFIX)
        .push(") THEN ")
        .push_bind(crate::audit::EDITORIAL_PAGE_ROUTE)
        .push(" ELSE ")
        .push(TARGET)
        .push(" END)) AS visible(target) WHERE TRUE");
    if !binding_alerts {
        query
            .push(" AND action IS DISTINCT FROM ")
            .push_bind(crate::audit::PLAYERDATA_BINDING_CONFLICT);
    }
    if let Some(request) = filter.request_id {
        query.push(" AND request_id = ").push_bind(request);
    }
    if let Some(admin) = filter.admin {
        query.push(" AND actor = ").push_bind(admin);
    }
    if let Some(operation) = &filter.operation {
        query
            .push(" AND COALESCE(operation, action) = ")
            .push_bind(operation);
    }
    if let Some(target) = &filter.target {
        query.push(" AND visible.target = ").push_bind(target);
    }
    if let Some(cursor) = filter.before {
        query
            .push(" AND (created_at, id) < (")
            .push_bind(cursor.created_at)
            .push(", ")
            .push_bind(cursor.id)
            .push(")");
    }
    let mut events = query
        .push(" ORDER BY created_at DESC, id DESC LIMIT ")
        .push_bind(PAGE_SIZE as i64 + 1)
        .build_query_as::<Event>()
        .fetch_all(pool)
        .await?;
    let has_more = events.len() > PAGE_SIZE;
    events.truncate(PAGE_SIZE);
    let next_query = if has_more {
        let last = events.last().ok_or(Error::Unavailable)?;
        Some(page_query(
            filter,
            lang,
            Some(Cursor {
                created_at: last.created_at,
                id: last.id,
            }),
            filter.game_after,
            filter.game_before.as_ref(),
        )?)
    } else {
        None
    };
    let mut args = fluent_bundle::FluentArgs::new();
    args.set("count", events.len());
    let count =
        super::locale::message(lang, "audit-count", Some(&args), true).ok_or(Error::Unavailable)?;
    Ok(Rows {
        heading: if lang == "pl" {
            "Platforma · dziennik audytu".into()
        } else {
            "Platform · audit log".into()
        },
        count,
        entries: events
            .into_iter()
            .map(|event| Entry {
                details: format!(
                    "{} · {} · {}",
                    event.request_id, event.admin, event.operation
                ),
                target: event.target.clone(),
                target_hidden: tr(lang, "audit-target-hidden"),
                annotation: event.annotation(lang),
                changes: changes(
                    lang,
                    &event.action,
                    event.target.as_deref().unwrap_or_default(),
                    &event.before,
                    &event.after,
                ),
                timestamp: super::locale::date(lang, event.created_at),
                datetime: event
                    .created_at
                    .to_offset(UtcOffset::UTC)
                    .format(&Rfc3339)
                    .unwrap_or_default(),
            })
            .collect(),
        next_query,
    })
}

fn page_query(
    filter: &Filter,
    lang: &str,
    before: Option<Cursor>,
    game_after: Option<Uuid>,
    game_before: Option<&GameCursor>,
) -> Result<String, Error> {
    let platform_cursor = before.map(Cursor::encode).transpose()?;
    let game_cursor = game_before.map(GameCursor::encode);
    let request_id = filter.request_id.map(|id| id.to_string());
    let admin = filter.admin.map(|id| id.to_string());
    let game_after = game_after.map(|id| id.to_string());
    let pairs = [
        ("lang", Some(lang)),
        ("request_id", request_id.as_deref()),
        ("admin", admin.as_deref()),
        ("operation", filter.operation.as_deref()),
        ("target", filter.target.as_deref()),
        (
            "target_kind",
            filter.target_kind.map(TargetKind::form_value),
        ),
        ("before", platform_cursor.as_deref()),
        ("game_before", game_cursor.as_deref()),
        ("game_after", game_after.as_deref()),
    ];
    serde_urlencoded::to_string(
        pairs
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect::<Vec<_>>(),
    )
    .map_err(|_| Error::Unavailable)
}

enum Field {
    Id,
    Role,
    Permissions,
    ControlStatus,
}

impl Field {
    fn value(&self, value: &Value) -> Option<String> {
        match self {
            Self::Id => value
                .as_str()?
                .parse::<Uuid>()
                .ok()
                .map(|id| id.to_string()),
            Self::Role => Self::Id.value(value).or_else(|| {
                BuiltInRole::ALL
                    .iter()
                    .map(|role| role.key())
                    .find(|key| Some(*key) == value.as_str())
                    .map(str::to_owned)
            }),
            Self::Permissions => {
                let permissions = value.as_array()?;
                if permissions.len() > Permission::ALL.len() {
                    return None;
                }
                let keys: Option<Vec<_>> = permissions
                    .iter()
                    .map(|item| Some(item.as_str()?.parse::<Permission>().ok()?.as_str()))
                    .collect();
                Some(format!("[{}]", keys?.join(", ")))
            }
            Self::ControlStatus => crate::control::Status::deserialize(value)
                .ok()
                .map(|status| status.as_str().to_owned()),
        }
    }
}

// Keep the legal targets aligned with content::pages::legal.
const LEGAL_PAGE_TARGETS: &[&str] = &["terms-of-service", "privacy-policy", "cookie-policy"];

const EDITORIAL_PAGE_ACTIONS: &[&str] = &["cms.page.saved", "cms.page.deleted"];
const LEGAL_PAGE_FIELDS: &[&str] = &["legal_version", "legal_effective_date"];

// The same allowlist drives snapshot projection and localized rendering.
const ACTION_FIELDS: &[(&[&str], &[&str])] = &[
    (&["rbac.role.created"], &["key", "permissions"]),
    (&["rbac.role.permissions_changed"], &["permissions"]),
    (
        &[
            "rbac.role.granted",
            "rbac.role.revoked",
            "rbac.first_admin.bootstrapped",
        ],
        &["assigned", "role"],
    ),
    (
        &[
            "support.ticket_status_changed",
            "support.ticket_replied",
            "support.ticket_internal_note_added",
        ],
        &["status", "lock_version"],
    ),
    (
        &["support.ticket_priority_changed"],
        &["priority", "lock_version"],
    ),
    (
        &["support.ticket_assigned"],
        &["assigned_to", "lock_version"],
    ),
    (
        &["support.enforcement_appeal_submitted"],
        &["status", "version"],
    ),
    (
        &["support.enforcement_command_issued"],
        &["decision_revision", "profile", "intent"],
    ),
    (
        &[
            "sanctions.apply_review_requested",
            "sanctions.apply_review_approved",
            "sanctions.lift_review_requested",
            "sanctions.lift_review_approved",
        ],
        &["kind", "revision", "authority"],
    ),
    (
        &[
            "commerce.requested",
            "commerce.approved",
            "commerce.cancelled",
            "commerce.denied",
        ],
        &[
            "command",
            "pending",
            "allowed",
            "requested_by",
            "status",
            "queued",
            "amount",
            "coins",
            "credited",
            "days",
            "frozen",
            "revoked",
            "revision",
        ],
    ),
    (
        &["commerce.payment.reviewed", "commerce.checkout.reviewed"],
        &["review"],
    ),
    (
        &[
            "store.catalog.offer.staged",
            "store.catalog.price.staged",
            "store.catalog.activation_requested",
            "store.catalog.activated",
        ],
        &[
            "revision",
            "requested_revision",
            "unit_price",
            "requested_by",
        ],
    ),
    (&["players.kick"], &["native_security_generation"]),
    (
        &[
            "support.enforcement_created",
            "support.enforcement_sanction_applied",
            "support.enforcement_sanction_revoked",
            "support.enforcement_updated",
            "support.enforcement_appeal_updated",
        ],
        &[
            "profile",
            "category",
            "status",
            "pending",
            "effective_at_ms",
            "expires_at_ms",
            "appeal_status",
            "lock_version",
        ],
    ),
    (
        &[
            "support.enforcement_approved",
            "support.enforcement_withdrawn",
            "support.enforcement_revoked",
        ],
        &["status", "lock_version"],
    ),
    (
        &["cms.news_created", "cms.news_updated", "cms.news_deleted"],
        &[
            "slug",
            "title",
            "title_pl",
            "published_at",
            "translation_published_at",
        ],
    ),
    (EDITORIAL_PAGE_ACTIONS, &["locale", "title", "published_at"]),
    (
        &["events.event_created", "events.event_updated"],
        &["status"],
    ),
    (&["events.status_changed"], &["status", "version"]),
    (&["portal.announcement_saved"], &["state"]),
    (
        &[
            "staff.invite.created",
            "staff.invite.revoked",
            "staff.invite.accepted",
        ],
        &["status"],
    ),
    (&["staff.invite.approved"], &["approved_by"]),
    (
        &[
            "rbac.invitation.created",
            "rbac.invitation.revoked",
            "rbac.invitation.accepted",
        ],
        &["role", "assigned", "status"],
    ),
    (&["admin.access.denied"], &["allowed"]),
    (&["admin.control.transition"], &["status"]),
    (&["registration.policy.confirmed"], &["confirmed"]),
    (&["cms.news_media_replaced"], &["media_id"]),
    (&["news.discussion.moderated"], &["status"]),
];

fn fields(action: &str, target: &str) -> impl Iterator<Item = &'static str> {
    let base = ACTION_FIELDS
        .iter()
        .find(|(actions, _)| actions.contains(&action))
        .map_or(&[][..], |(_, fields)| *fields);
    let legal = if EDITORIAL_PAGE_ACTIONS.contains(&action) && LEGAL_PAGE_TARGETS.contains(&target)
    {
        LEGAL_PAGE_FIELDS
    } else {
        &[]
    };
    base.iter().chain(legal).copied().chain(["email"])
}

#[derive(PartialEq, Eq)]
enum PublicationTime {
    Absent,
    Known(OffsetDateTime),
    Unknown,
}

fn publication_time(value: &Value) -> PublicationTime {
    if value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty()) {
        return PublicationTime::Absent;
    }
    let Some(text) = value.as_str() else {
        return PublicationTime::Unknown;
    };
    // The old news editor round-tripped PostgreSQL text such as "2020-01-01 00:00:00+00".
    let mut timestamp = text.replacen(' ', "T", 1);
    if timestamp
        .as_bytes()
        .iter()
        .rev()
        .nth(2)
        .is_some_and(|byte| matches!(byte, b'+' | b'-'))
    {
        timestamp.push_str(":00");
    }
    OffsetDateTime::parse(&timestamp, &Rfc3339)
        .map_or(PublicationTime::Unknown, PublicationTime::Known)
}

impl PublicationTime {
    fn display(self, lang: &str) -> Option<String> {
        match self {
            Self::Absent => None,
            Self::Known(time) => time.to_offset(UtcOffset::UTC).format(&Rfc3339).ok(),
            Self::Unknown => Some(tr(lang, "audit-diff-unknown")),
        }
    }
}

fn hidden_field(field: &str) -> bool {
    matches!(
        field,
        "title" | "title_pl" | "legal_version" | "slug" | "key"
    )
}

fn workflow_label(lang: &str, field: &str, text: &str) -> String {
    let known = match field {
        "priority" => crate::support::PRIORITIES.contains(&text),
        "kind" => matches!(text, "ban" | "mute" | "jail"),
        "authority" => text == "platform_review",
        "profile" => matches!(text, "MUTE" | "JAIL" | "BAN"),
        "intent" => matches!(text, "REVOKE" | "APPLY"),
        "command" => matches!(
            text,
            "grant"
                | "revoke"
                | "adjust"
                | "freeze_outgoing"
                | "unfreeze_outgoing"
                | "lift_recovery_hold"
                | "reverse_transfer"
                | "refund"
                | "refund_coins"
                | "reconcile"
                | "request_service_refund"
                | "pay_service_refund"
        ),
        "category" => matches!(text, "warning" | "restriction" | "suspension"),
        "appeal_status" => matches!(
            text,
            "none" | "requested" | "reviewing" | "accepted" | "rejected"
        ),
        "state" => matches!(text, "draft" | "published"),
        "status" => matches!(
            text,
            "draft"
                | "scheduled"
                | "published"
                | "archived"
                | "pending"
                | "active"
                | "expired"
                | "revoked"
                | "accepted"
                | "rejected"
                | "open"
                | "waiting_user"
                | "waiting_staff"
                | "resolved"
                | "closed"
                | "requested"
                | "reviewing"
                | "none"
                | "cancelled"
                | "withdrawn"
                | "hidden"
        ),
        _ => false,
    };
    if known {
        tr(lang, &format!("audit-value-{text}"))
    } else {
        tr(lang, "audit-diff-unknown")
    }
}

fn display(lang: &str, action: &str, field: &str, value: &Value) -> Option<String> {
    match (field, value) {
        ("email", Value::String(email)) => {
            let (local, domain) = email.split_once('@')?;
            let initial = local.chars().next()?;
            (!domain.is_empty() && !domain.contains('@') && !initial.is_control())
                .then(|| format!("{initial}•••@•••"))
        }
        ("permissions", _) => Field::Permissions.value(value),
        ("role", _) => Field::Role.value(value),
        ("revision" | "requested_revision", Value::String(value))
            if action.starts_with("store.catalog.") && !value.is_empty() =>
        {
            Some(tr(lang, "audit-diff-hidden"))
        }
        ("revision" | "decision_revision" | "days" | "unit_price" | "credited", _) => {
            value.as_i64().filter(|n| *n >= 0).map(|n| n.to_string())
        }
        ("amount" | "coins", _) => value.as_i64().map(|n| n.to_string()),
        ("assigned_to" | "review" | "media_id", _) => Field::Id.value(value),
        ("status", _) if action == "admin.control.transition" => Field::ControlStatus.value(value),
        (
            "queued" | "revoked" | "frozen" | "assigned" | "pending" | "allowed" | "confirmed",
            Value::Bool(value),
        ) => Some(tr(
            lang,
            if *value {
                "audit-diff-yes"
            } else {
                "audit-diff-no"
            },
        )),
        (
            "effective_at_ms"
            | "expires_at_ms"
            | "lock_version"
            | "native_security_generation"
            | "version",
            Value::Number(value),
        ) => value.as_i64().filter(|n| *n >= 0).map(|n| n.to_string()),
        (field, Value::String(text)) if hidden_field(field) && !text.is_empty() => {
            Some(tr(lang, "audit-diff-hidden"))
        }
        (
            "priority" | "profile" | "kind" | "authority" | "command" | "intent" | "category"
            | "status" | "appeal_status" | "state",
            Value::String(text),
        ) if !text.is_empty() => Some(workflow_label(lang, field, text)),
        ("approved_by" | "requested_by", _) => Field::Id.value(value),
        ("locale", Value::String(text)) if matches!(text.as_str(), "en" | "pl") => {
            Some(text.clone())
        }
        ("legal_effective_date", Value::String(text)) => {
            let date = time::Date::parse(
                text,
                time::macros::format_description!("[year]-[month]-[day]"),
            )
            .ok()?;
            Some(date.to_string())
        }
        _ => None,
    }
}

// Commerce writes use both the staff action projection and the original command envelope.
// Only inspect these exact paths, never walk arbitrary nested objects.
fn snapshot_field<'a>(snapshot: &'a Value, action: &str, field: &str) -> &'a Value {
    if action.starts_with("commerce.") {
        if field == "command" && snapshot["command"].is_object() {
            return &snapshot["command"]["kind"];
        }
        for object in [
            snapshot,
            &snapshot["details"],
            &snapshot["result"],
            &snapshot["details"]["result"],
        ] {
            if let Some(value) = object.get(field) {
                return value;
            }
        }
        return &Value::Null;
    }
    snapshot.get(field).unwrap_or(&Value::Null)
}

fn changes(lang: &str, action: &str, target: &str, before: &Value, after: &Value) -> Vec<Change> {
    // Older page deletions stored the submitted form in the after snapshot.
    let after = if action == "cms.page.deleted" {
        &Value::Null
    } else {
        after
    };
    let initial_approver_requester = (action == "rbac.role.granted"
        && after.get("bootstrap").and_then(Value::as_str) == Some("second-admin"))
    .then_some("requested_by");
    fields(action, target)
        .chain(initial_approver_requester)
        .filter_map(|field| {
            let previous = snapshot_field(before, action, field);
            let current = snapshot_field(after, action, field);
            if previous == current {
                return None;
            }
            let (mut previous_display, mut current_display) =
                if matches!(field, "published_at" | "translation_published_at") {
                    let previous = publication_time(previous);
                    let current = publication_time(current);
                    if previous == current && previous != PublicationTime::Unknown {
                        return None;
                    }
                    (previous.display(lang), current.display(lang))
                } else {
                    (
                        display(lang, action, field, previous),
                        display(lang, action, field, current),
                    )
                };
            if (hidden_field(field)
                || (action.starts_with("store.catalog.")
                    && matches!(field, "revision" | "requested_revision")))
                && current_display.is_some()
            {
                current_display = Some(tr(lang, "audit-diff-hidden-change"));
            }
            if field == "appeal_status"
                && before.is_object()
                && previous.is_null()
                && current_display.is_some()
            {
                // Legacy sanction edits recorded the current workflow status only in after.
                // An appeal decision can still show its recorded outcome with an unknown prior value.
                if action != "support.enforcement_appeal_updated" {
                    return None;
                }
                previous_display = Some(tr(lang, "audit-diff-unknown"));
            }
            if (previous_display.is_none() && current_display.is_none())
                || (!matches!(field, "email" | "published_at" | "translation_published_at")
                    && previous_display == current_display)
            {
                return None;
            }
            Some(Change {
                field: tr(lang, &format!("audit-field-{}", field.replace('_', "-"))),
                before: previous_display.unwrap_or_else(|| "—".into()),
                after: current_display.unwrap_or_else(|| "—".into()),
            })
        })
        .collect()
}

pub(crate) async fn page<B: Backend>(
    State(state): State<Arc<Console<B>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    headers: axum::http::HeaderMap,
    Query(mut filter): Query<Filter>,
) -> Result<Response, Error> {
    let platform = state.check(actor, "audit.view").await.is_ok();
    let game = state.check(actor, "game.audit.read").await.is_ok();
    if !platform && !game {
        return Err(Error::Denied);
    }
    filter.validate()?;
    let game_available = game && state.backend.advertised("admin.ledger.query").await;
    if !game_available {
        filter.game_after = None;
        filter.game_before = None;
        filter.target_kind = None;
    } else if filter.target.is_none() {
        filter.target_kind = None;
    }
    let lang = super::locale::select(filter.lang.as_deref(), &headers).ok_or(Error::BadInput)?;
    filter.lang = Some(lang.to_owned());
    let mut page = Page::new(lang, "audit");
    page.navigation(&state, actor).await;
    if state.backend.approval_review()
        && state
            .check(actor, super::approvals::PERMISSION.as_str())
            .await
            .is_ok()
    {
        page.show_approvals();
    }
    if platform {
        let binding_alerts = state
            .check(
                actor,
                crate::rbac::Permission::ReadPlayerdataBindingAlerts.as_str(),
            )
            .await
            .is_ok();
        page.audit_rows = Some(platform_rows(&state.pool, &filter, lang, binding_alerts).await?);
        super::record_console_view(&state.pool, actor, Uuid::now_v7(), "audit.platform",
            serde_json::json!({"binding_alerts": binding_alerts, "source_request_id": filter.request_id})).await.map_err(|_| Error::Unavailable)?;
        page.audit_diff = Some(DiffLabels {
            field: tr(lang, "audit-diff-field"),
            before: tr(lang, "audit-diff-before"),
            after: tr(lang, "audit-diff-after"),
        });
    }
    let ledger = if game_available {
        let result = async {
            let ledger = state
                .backend
                .for_navigation(session, &headers)
                .ledger(actor, &filter)
                .await?;
            if let Some(snapshot) = &ledger {
                super::players::record_read(
                    &state.pool,
                    actor,
                    snapshot.query_id,
                    "ledger",
                    "admin.ledger.query",
                )
                .await?;
            }
            Ok(ledger)
        }
        .await;
        match result {
            Ok(ledger) => ledger,
            // The Game ledger and its read audit fail independently of the
            // Platform log, which is still shown to a viewer allowed to read it.
            Err(error @ Error::Read(super::GameReadError::InvalidTarget, _))
                if filter.game_after.is_some() =>
            {
                return Err(error);
            }
            Err(Error::Waiting) => {
                page.waiting.push("game-source");
                None
            }
            Err(_) if platform => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let ledger_scope = ledger.as_ref().map(|_| tr(lang, "audit-game-page-scope"));
    let game_filters = game_available.then(|| GameFilters {
        label: tr(lang, "game-target-kind"),
        any: tr(lang, "game-target-any"),
        character: tr(lang, "character"),
        world: tr(lang, "game-target-world"),
        kind: filter.target_kind.map(TargetKind::form_value),
    });
    let mut game_partial = None;
    let (lines, game_next) = {
        let mut game_next = None;
        let lines = if let Some(snapshot) = &ledger {
            if snapshot.next_cursor.as_ref().is_some_and(|next| {
                filter
                    .game_before
                    .as_ref()
                    .is_none_or(|cursor| cursor.peer != next.peer)
            }) {
                game_next = Some(page_query(
                    &filter,
                    lang,
                    filter.before,
                    Some(snapshot.query_id),
                    None,
                )?);
            }
            if filter.has_local_game_filter() {
                game_partial = Some(tr(lang, "game-audit-partial"));
            }
            let scope_free = tr(lang, "game-target-none");
            let mut lines: Vec<_> = snapshot
                .rows
                .iter()
                .filter(|r| {
                    filter.request_id.is_none_or(|id| id == r.request_id)
                        && filter.admin.is_none_or(|id| id.to_string() == r.admin)
                        && filter
                            .operation
                            .as_ref()
                            .is_none_or(|op| op == &r.operation)
                        && r.target.matches(&filter)
                })
                .take(PAGE_SIZE)
                .map(|r| {
                    let target = filter
                        .target
                        .as_deref()
                        .or_else(|| r.target.selected(filter.target_kind))
                        .unwrap_or(&scope_free);
                    format!(
                        "{} · {} · {} · {} · {} · {} · {}",
                        r.request_id,
                        r.ledger_id,
                        r.admin,
                        r.operation,
                        target,
                        r.status,
                        r.observed_at,
                    )
                })
                .collect();
            if lines.is_empty() && game_next.is_some() {
                lines.push(tr(lang, "game-audit-page-empty"));
            }
            Some(lines)
        } else {
            None
        };
        (lines, game_next)
    };
    page.game_section(
        "game-source",
        lines,
        game_next,
        ledger
            .as_ref()
            .map(|snapshot| (snapshot.observed_at.as_str(), snapshot.partial)),
    );
    page.source = tr(
        lang,
        match (platform, game_available) {
            (true, true) => "combined-source",
            (true, false) => "platform-audit-source",
            _ => "game-source",
        },
    );
    if platform {
        let target = filter
            .request_id
            .map_or_else(|| "audit".to_owned(), |id| id.to_string());
        super::commands::view_audit(&state.pool, actor, "console.audit.viewed", &target)
            .await
            .map_err(|_| Error::Unavailable)?;
    }
    page.audit_filter = Some(filter);
    let html = AuditPage {
        page,
        ledger_scope,
        game_filters,
        game_partial,
    }
    .render()
    .map_err(|_| Error::Unavailable)?;
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(html),
    )
        .into_response())
}

#[cfg(test)]
#[path = "audit_tests.rs"]
mod tests;

pub(crate) struct DiffLabels {
    pub field: String,
    pub before: String,
    pub after: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub field: String,
    pub before: String,
    pub after: String,
}
