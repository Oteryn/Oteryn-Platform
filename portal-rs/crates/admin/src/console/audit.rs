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

use serde_json::Value;
use sqlx::PgPool;
use std::{str::FromStr, sync::Arc};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use uuid::Uuid;

const PAGE_SIZE: usize = 100;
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
        if self.request_id.is_some_and(|id| id.is_nil()) || self.admin.is_some_and(|id| id.is_nil())
        {
            return Err(Error::BadInput);
        }
        for value in [&self.operation, &self.target].into_iter().flatten() {
            if value.trim().is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
                return Err(Error::BadInput);
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone)]
pub struct LedgerSnapshot {
    pub query_id: Uuid,
    pub rows: Vec<LedgerRow>,
}
#[derive(Debug, Clone)]
pub struct LedgerRow {
    pub request_id: Uuid,
    pub ledger_id: String,
    pub admin: String,
    pub operation: String,
    pub target: String,
    pub status: String,
    pub observed_at: String,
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
        &["rbac.role.granted", "rbac.role.revoked"],
        &["assigned", "role"],
    ),
    (&["players.kick"], &["native_security_generation"]),
    (
        &[
            "rbac.invitation.created",
            "rbac.invitation.revoked",
            "rbac.invitation.accepted",
        ],
        &["role", "assigned", "status"],
    ),
    (&["admin.access.denied"], &["allowed"]),
    (
        &["admin.control.transition", "news.discussion.moderated"],
        &["status"],
    ),
    (&["registration.policy.confirmed"], &["confirmed"]),
    (&["cms.news_media_replaced"], &["media_id"]),
    (
        &[
            "support.enforcement_created",
            "support.enforcement_updated",
            "support.enforcement_appeal_updated",
        ],
        &[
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
        ),
        _ => false,
    };
    if known {
        tr(lang, &format!("audit-value-{text}"))
    } else {
        tr(lang, "audit-diff-unknown")
    }
}

fn display(lang: &str, field: &str, value: &Value) -> Option<String> {
    match (field, value) {
        ("email", Value::String(email)) => {
            let (local, domain) = email.split_once('@')?;
            let initial = local.chars().next()?;
            (!domain.is_empty() && !domain.contains('@') && !initial.is_control())
                .then(|| format!("{initial}•••@•••"))
        }
        ("permissions", Value::Array(values)) => {
            let permissions = values
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()?;
            Some(if permissions.is_empty() {
                "[]".into()
            } else {
                permissions.join(", ")
            })
        }
        ("assigned" | "pending", Value::Bool(value)) => Some(tr(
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
        ) => Some(value.to_string()),
        (field, Value::String(text)) if hidden_field(field) && !text.is_empty() => {
            Some(tr(lang, "audit-diff-hidden"))
        }
        ("category" | "status" | "appeal_status" | "state", Value::String(text))
            if !text.is_empty() =>
        {
            Some(workflow_label(lang, field, text))
        }
        ("approved_by", Value::String(text)) => Uuid::parse_str(text).ok().map(|id| id.to_string()),
        ("locale" | "legal_effective_date", Value::String(text)) if !text.is_empty() => {
            Some(text.clone())
        }
        _ => None,
    }
}

fn changes(lang: &str, action: &str, target: &str, before: &Value, after: &Value) -> Vec<Change> {
    // Older page deletions stored the submitted form in the after snapshot.
    let after = if action == "cms.page.deleted" {
        &Value::Null
    } else {
        after
    };
    fields(action, target)
        .filter_map(|field| {
            let previous = before.get(field).unwrap_or(&Value::Null);
            let current = after.get(field).unwrap_or(&Value::Null);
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
                        display(lang, field, previous),
                        display(lang, field, current),
                    )
                };
            if hidden_field(field) && current_display.is_some() {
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

pub(crate) struct Rows {
    pub heading: String,
    pub count: String,
    pub entries: Vec<Entry>,
    pub next_query: Option<String>,
}

pub(crate) struct Entry {
    pub details: String,
    pub target: String,
    pub target_hidden: bool,
    pub role_context: String,
    pub changes: Vec<String>,
    pub timestamp: String,
    pub datetime: String,
}

#[derive(Template)]
#[template(path = "audit.html", config = "src/console/templates/askama.toml")]
struct AuditPage {
    page: Page,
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
}

impl Event {
    fn target_summary(&self, lang: &str) -> std::borrow::Cow<'_, str> {
        match &self.target {
            Some(target) => target.as_str().into(),
            None => tr(lang, "audit-target-hidden").into(),
        }
    }

    fn role_context(&self, lang: &str) -> String {
        if !matches!(
            self.action.as_str(),
            "rbac.role.granted" | "rbac.role.revoked"
        ) {
            return String::new();
        }
        [&self.after, &self.before]
            .into_iter()
            .filter_map(|snapshot| snapshot.get("role")?.as_str())
            .find_map(|role| Uuid::parse_str(role).ok())
            .map(|role| format!(" · {} {role}", tr(lang, "audit-field-role")))
            .unwrap_or_default()
    }
}

async fn platform_events(
    pool: &PgPool,
    filter: &Filter,
    binding_alerts: bool,
) -> Result<Vec<Event>, sqlx::Error> {
    let allowed: serde_json::Map<String, Value> = ACTION_FIELDS
        .iter()
        .flat_map(|(actions, fields)| {
            let fields = serde_json::json!(fields);
            actions
                .iter()
                .map(move |action| ((*action).to_owned(), fields.clone()))
        })
        .collect();
    sqlx::query_as(include_str!("audit_rows.sql"))
        .bind(filter.request_id)
        .bind(filter.admin)
        .bind(&filter.operation)
        .bind(&filter.target)
        .bind(Value::Object(allowed))
        .bind(EDITORIAL_PAGE_ACTIONS)
        .bind(LEGAL_PAGE_TARGETS)
        .bind(serde_json::json!(LEGAL_PAGE_FIELDS))
        .bind(crate::audit::EDITORIAL_PAGE_PATH_PREFIX)
        .bind(crate::audit::EDITORIAL_PAGE_ROUTE)
        .bind(binding_alerts)
        .bind(filter.before.map(|cursor| cursor.created_at))
        .bind(filter.before.map(|cursor| cursor.id))
        .bind(PAGE_SIZE as i64 + 1)
        .fetch_all(pool)
        .await
}

async fn platform_rows(
    pool: &PgPool,
    filter: &Filter,
    lang: &str,
    binding_alerts: bool,
) -> Result<Rows, Error> {
    let mut events = platform_events(pool, filter, binding_alerts).await?;
    let has_more = events.len() > PAGE_SIZE;
    events.truncate(PAGE_SIZE);
    let next_query = if has_more {
        Some(next_query(
            filter,
            lang,
            events.last().ok_or(Error::Unavailable)?,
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
                    "{} · {} · {} · ",
                    event.request_id, event.admin, event.operation
                ),
                target: event.target_summary(lang).into_owned(),
                target_hidden: event.target.is_none(),
                role_context: event.role_context(lang),
                changes: changes(
                    lang,
                    &event.action,
                    event.target.as_deref().unwrap_or_default(),
                    &event.before,
                    &event.after,
                )
                .into_iter()
                .map(|change| format!("{}: {} → {}", change.field, change.before, change.after))
                .chain(diff(&event.action, &event.before, &event.after))
                .collect(),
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

fn next_query(filter: &Filter, lang: &str, last: &Event) -> Result<String, Error> {
    let timestamp = last
        .created_at
        .to_offset(UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(|_| Error::Unavailable)?;
    let cursor = format!("{timestamp}~{}", last.id);
    let request_id = filter.request_id.map(|id| id.to_string());
    let admin = filter.admin.map(|id| id.to_string());
    let pairs = [
        ("lang", Some(lang)),
        ("request_id", request_id.as_deref()),
        ("admin", admin.as_deref()),
        ("operation", filter.operation.as_deref()),
        ("target", filter.target.as_deref()),
        ("before", Some(cursor.as_str())),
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
    Bool,
    Id,
    Role,
    Permissions,
    ControlStatus,
    Choice(&'static [&'static str]),
}

impl Field {
    fn value(&self, value: &Value) -> Option<String> {
        match self {
            Self::Bool => value.as_bool().map(|value| value.to_string()),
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
            Self::Choice(choices) => {
                let text = value.as_str()?;
                choices.contains(&text).then(|| text.to_owned())
            }
        }
    }
}

/// Both the writer's action and the value type constrain what can be displayed.
fn diff(action: &str, before: &Value, after: &Value) -> Vec<String> {
    let fields: &[(&str, Field)] = match action {
        "rbac.role.created" | "rbac.role.permissions_changed" => {
            &[("permissions", Field::Permissions)]
        }
        "rbac.role.granted" | "rbac.role.revoked" => {
            &[("role", Field::Role), ("assigned", Field::Bool)]
        }
        "rbac.invitation.created" | "rbac.invitation.revoked" | "rbac.invitation.accepted" => &[
            ("role", Field::Role),
            ("assigned", Field::Bool),
            ("status", Field::Choice(&["pending", "revoked", "accepted"])),
        ],
        "admin.access.denied" => &[("allowed", Field::Bool)],
        "admin.control.transition" => &[("status", Field::ControlStatus)],
        "registration.policy.confirmed" => &[("confirmed", Field::Bool)],
        "cms.news_media_replaced" => &[("media_id", Field::Id)],
        "news.discussion.moderated" => &[(
            "status",
            Field::Choice(&["pending", "published", "rejected", "hidden"]),
        )],
        _ => &[],
    };
    fields
        .iter()
        .filter_map(|(key, field)| {
            let old = before.get(*key).and_then(|v| field.value(v));
            let new = after.get(*key).and_then(|v| field.value(v));
            (old != new).then(|| {
                format!(
                    "{key}: {} → {}",
                    old.as_deref().unwrap_or("—"),
                    new.as_deref().unwrap_or("—")
                )
            })
        })
        .collect()
}

pub(crate) async fn page<B: Backend>(
    State(state): State<Arc<Console<B>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    headers: axum::http::HeaderMap,
    Query(filter): Query<Filter>,
) -> Result<Response, Error> {
    let platform = state.check(actor, "audit.view").await.is_ok();
    let game = state.check(actor, "game.audit.read").await.is_ok();
    if !platform && !game {
        return Err(Error::Denied);
    }
    filter.validate()?;
    let lang = super::locale::select(filter.lang.as_deref(), &headers).ok_or(Error::BadInput)?;
    let mut page = Page::new(lang, "audit");
    if platform {
        let binding_alerts = state
            .check(actor, Permission::ReadPlayerdataBindingAlerts.as_str())
            .await
            .is_ok();
        page.audit_rows = Some(platform_rows(&state.pool, &filter, lang, binding_alerts).await?);
    }
    let ledger = if game && state.backend.advertised("admin.ledger.query").await {
        state
            .backend
            .for_navigation(session, &headers)
            .ledger(actor, &filter)
            .await?
    } else {
        None
    };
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
    page.section(
        "game-source",
        ledger.map(|snapshot| {
            snapshot
                .rows
                .into_iter()
                .filter(|r| {
                    filter.request_id.is_none_or(|id| id == r.request_id)
                        && filter.admin.is_none_or(|id| id.to_string() == r.admin)
                        && filter
                            .operation
                            .as_ref()
                            .is_none_or(|op| op == &r.operation)
                        && filter
                            .target
                            .as_ref()
                            .is_none_or(|target| target == &r.target)
                })
                .take(100)
                .map(|r| {
                    format!(
                        "{} · {} · {} · {} · {} · {} · {}",
                        r.request_id,
                        r.ledger_id,
                        r.admin,
                        r.operation,
                        r.target,
                        r.status,
                        r.observed_at
                    )
                })
                .collect()
        }),
    );
    page.source = tr(
        lang,
        if platform {
            "combined-source"
        } else {
            "game-source"
        },
    );
    page.audit_filter = Some(filter);
    let html = AuditPage { page }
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
