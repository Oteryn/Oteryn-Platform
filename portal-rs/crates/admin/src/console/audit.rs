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
const TARGET: &str =
    "COALESCE(admin_control_target->>'character_id', admin_control_target->>'view', target)";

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
        if self.request_id.is_some_and(|id| id.is_nil()) || self.admin.is_some_and(|id| id.is_nil())
        {
            return Err(Error::BadInput);
        }
        for value in [&self.operation, &self.target].into_iter().flatten() {
            if value.trim().is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
                return Err(Error::BadInput);
            }
        }
        let today = OffsetDateTime::now_utc().replace_time(time::Time::MIDNIGHT);
        if self.game_before.as_ref().is_some_and(|cursor| {
            cursor.day > today || cursor.day < today - time::Duration::days(1)
        }) {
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
    pub rows: Vec<LedgerRow>,
    pub next_cursor: Option<GameCursor>,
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
    fn selected(&self, kind: Option<TargetKind>) -> Option<&str> {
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
    pub changes: Vec<String>,
    pub timestamp: String,
    pub datetime: String,
}

#[derive(Template)]
#[template(path = "audit.html", config = "src/console/templates/askama.toml")]
struct AuditPage {
    page: Page,
    game_filters: Option<GameFilters>,
    game_next: Option<String>,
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
    target: String,
    created_at: OffsetDateTime,
    before: Value,
    after: Value,
}

async fn platform_rows(pool: &PgPool, filter: &Filter, lang: &str) -> Result<Rows, Error> {
    let mut query = QueryBuilder::<Postgres>::new(
        "SELECT id, request_id, COALESCE(actor::text, actor_source, '') AS admin,
                action, COALESCE(operation, action) AS operation, ",
    );
    query
        .push(TARGET)
        .push(" AS target, created_at, before, after FROM audit_log WHERE TRUE");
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
        query
            .push(" AND ")
            .push(TARGET)
            .push(" = ")
            .push_bind(target);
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
                    "{} · {} · {} · {}",
                    event.request_id, event.admin, event.operation, event.target
                ),
                changes: diff(&event.action, &event.before, &event.after),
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
    game_before: Option<&GameCursor>,
) -> Result<String, Error> {
    let platform_cursor = before.map(Cursor::encode).transpose()?;
    let game_cursor = game_before.map(GameCursor::encode);
    let request_id = filter.request_id.map(|id| id.to_string());
    let admin = filter.admin.map(|id| id.to_string());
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
        filter.game_before = None;
        filter.target_kind = None;
    } else if filter.target.is_none() {
        filter.target_kind = None;
    }
    let lang = super::locale::select(filter.lang.as_deref(), &headers).ok_or(Error::BadInput)?;
    filter.lang = Some(lang.to_owned());
    let mut page = Page::new(lang, "audit");
    if platform {
        page.audit_rows = Some(platform_rows(&state.pool, &filter, lang).await?);
    }
    let ledger = if game_available {
        let backend = state.backend.for_navigation(session, &headers);
        let result = async {
            let ledger = backend.ledger(actor, &filter).await?;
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
            Err(_) if platform => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let game_filters = game_available.then(|| GameFilters {
        label: tr(lang, "game-target-kind"),
        any: tr(lang, "game-target-any"),
        character: tr(lang, "character"),
        world: tr(lang, "game-target-world"),
        kind: filter.target_kind.map(TargetKind::form_value),
    });
    let mut game_next = None;
    let mut game_partial = None;
    if game {
        let lines = if let Some(snapshot) = ledger {
            if let Some(cursor) = snapshot.next_cursor.filter(|next| {
                filter
                    .game_before
                    .as_ref()
                    .is_none_or(|cursor| cursor.peer != next.peer)
            }) {
                game_next = Some(page_query(&filter, lang, filter.before, Some(&cursor))?);
            }
            if filter.has_local_game_filter() {
                game_partial = Some(tr(lang, "game-audit-partial"));
            }
            let scope_free = tr(lang, "game-target-none");
            Some(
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
                    .collect(),
            )
        } else {
            None
        };
        page.section("game-source", lines);
    }
    page.source = tr(
        lang,
        match (platform, game) {
            (true, true) => "combined-source",
            (true, false) => "platform-audit-source",
            _ => "game-source",
        },
    );
    page.audit_filter = Some(filter);
    let html = AuditPage {
        page,
        game_filters,
        game_next,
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
