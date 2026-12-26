//! R1 player views. Only allowlisted fields reach templates; personal fields are
//! masked even when present in a verified response. Reads fail if auditing fails.
use super::access::{Backend, Console, Error, Page, language, tr};
use super::remediation::{Selection, View};
use crate::{
    audit::{
        AdminControlAudit, AdminControlAuditWriter, AuditContext, AuditOutcome, ReadView, RiskClass,
    },
    rbac::CheckContext,
};
use axum::{
    Extension,
    extract::{Query, State},
    response::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Input {
    pub lang: Option<String>,
    pub q: Option<String>,
    pub character: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub world: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory_after: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sanctions_after: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<Selection>,
}

impl<'de> Deserialize<'de> for Input {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let input = Input::deserialize(deserializer)?;
        if input.remediation.is_some()
            && (input.world.is_some()
                || input.inventory_after.is_some()
                || input.sanctions_after.is_some())
        {
            return Err(serde::de::Error::custom(
                "character dossier filters are invalid for remediation",
            ));
        }
        Ok(input)
    }
}

impl Serialize for Input {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Input::serialize(self, serializer)
    }
}

pub(super) fn valid_character_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

impl Input {
    pub fn validate(&self) -> Result<(), Error> {
        language(self.lang.as_deref())?;
        if (self.q.is_some() && self.character.is_some())
            || (self.remediation.is_some() && (self.q.is_some() || self.character.is_some()))
            || (self.character.is_none()
                && (self.inventory_after.is_some() || self.sanctions_after.is_some()))
        {
            return Err(Error::BadInput);
        }
        if let Some(q) = &self.q
            && (!(2..=64).contains(&q.chars().count())
                || !q
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '\'')))
        {
            return Err(Error::BadInput);
        }
        if self
            .character
            .as_deref()
            .is_some_and(|id| !valid_character_id(id))
        {
            return Err(Error::BadInput);
        }
        if let Some(world) = &self.world
            && ((self.character.is_none()
                && !(self.q.is_some() && crate::control::dispatch::enabled()))
                || world.trim().is_empty()
                || world.len() > 256
                || world.chars().any(char::is_control))
        {
            return Err(Error::BadInput);
        }
        Ok(())
    }

    pub(super) fn page_source(&self, operation: &str) -> Option<Uuid> {
        match operation {
            "player.inventory.get" => self.inventory_after,
            "sanction.list" => self.sanctions_after,
            _ => None,
        }
    }

    fn next_page(&self, snapshot: &Snapshot, operation: &str) -> Result<Option<String>, Error> {
        if !snapshot.has_next_page {
            return Ok(None);
        }
        let mut next = self.clone();
        match operation {
            "player.inventory.get" => next.inventory_after = Some(snapshot.request_id),
            "sanction.list" => next.sanctions_after = Some(snapshot.request_id),
            _ => return Err(Error::Unavailable),
        }
        serde_urlencoded::to_string(next)
            .map(Some)
            .map_err(|_| Error::Unavailable)
    }
}
#[derive(Debug, Clone)]
pub struct Character {
    pub id: String,
    pub name: String,
    pub world: String,
    pub level: u32,
    pub dossier: Option<Dossier>,
}
/// No contact details, IP addresses, credentials or payment fields.
#[derive(Debug, Clone)]
pub struct Dossier {
    pub vocation: String,
    pub skills: Vec<(String, u32)>,
    pub position: String,
    pub online: bool,
    pub premium: bool,
    pub guild: Option<String>,
    pub house: Option<String>,
    pub bank_balance: String,
    pub last_login_times: Vec<String>,
}
#[derive(Debug, Clone)]
pub struct Item {
    pub instance_id: String,
    pub type_id: String,
    pub location: String,
    pub count: String,
}
#[derive(Debug, Clone)]
pub struct StashBalance {
    pub type_id: String,
    pub count: String,
}
#[derive(Debug, Clone)]
pub struct Sanction {
    pub sanction_id: String,
    pub kind: String,
    pub active: bool,
}
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Correlated request id from the verified result, not a browser-supplied id.
    pub request_id: Uuid,
    pub observed_at: String,
    pub characters: Option<Vec<Character>>,
    pub inventory: Option<Vec<Item>>,
    pub stash_balances: Vec<StashBalance>,
    pub sanctions: Option<Vec<Sanction>>,
    pub has_next_page: bool,
}
/// The shared audit writer stores one R1 event before releasing the view.
pub(crate) async fn record_read(
    pool: &sqlx::PgPool,
    actor: CheckContext,
    request_id: Uuid,
    target: &str,
    operation: &str,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    let record = AdminControlAudit {
        context: AuditContext {
            actor: Some(actor.account),
            request_id,
        },
        admin_operation_id: request_id,
        operation: operation.to_owned(),
        risk_class: RiskClass::R1,
        target: if operation == "player.search" {
            json!({"view":"search"})
        } else if operation == "admin.ledger.query" {
            json!({"view":"ledger"})
        } else {
            json!({"character_id":target})
        },
        reason: None,
        approvals: json!([]),
        ip: None,
        user_agent: None,
        correlation_id: request_id,
        outcome: AuditOutcome::Succeeded,
        game_ledger_id: None,
    };
    let writer = AdminControlAuditWriter { enabled: true };
    if operation == ReadView::Dossier.operation() {
        writer.read_audit(&mut tx, ReadView::Dossier, record).await
    } else if operation == ReadView::Inventory.operation() {
        writer
            .read_audit(&mut tx, ReadView::Inventory, record)
            .await
    } else {
        writer.append(&mut tx, record).await
    }
    .map_err(|_| Error::Unavailable)?;
    tx.commit().await?;
    Ok(())
}
#[derive(Debug)]
pub(crate) struct Retry {
    pub request: String,
    pub character: String,
    pub world: String,
    pub operation: &'static str,
    pub label: String,
    pub message: String,
}

async fn read_snapshot<B: Backend>(
    state: &Console<B>,
    page: &mut Page,
    actor: CheckContext,
    input: &Input,
    operation: &'static str,
    section: &'static str,
) -> Result<Option<Snapshot>, Error> {
    match state.backend.players(actor, input, operation).await {
        Err(Error::Retryable(request, status, world)) => {
            let character = input.character.clone().ok_or(Error::Unavailable)?;
            // Keep the original UUID for first-page retries. The existing hidden
            // request field carries only source IDs, never Game cursor values.
            let request = match (input.inventory_after, input.sanctions_after) {
                (None, None) => request.to_string(),
                (inventory, sanctions) => format!(
                    "{request}:{}:{}",
                    inventory.map(|id| id.to_string()).unwrap_or_default(),
                    sanctions.map(|id| id.to_string()).unwrap_or_default()
                ),
            };
            page.retries.push(Retry {
                request,
                character,
                world,
                operation,
                label: tr(page.lang, section),
                message: tr(
                    page.lang,
                    match status {
                        super::QueryStatus::Failed => "query-failed",
                        super::QueryStatus::Rejected => "query-rejected",
                        super::QueryStatus::Expired => "query-expired",
                        super::QueryStatus::Cancelled => "query-cancelled",
                        super::QueryStatus::Superseded => "query-superseded",
                        _ => return Err(Error::Unavailable),
                    },
                ),
            });
            Ok(None)
        }
        Err(Error::SanctionsUnavailable) if operation == "sanction.list" => Ok(None),
        Err(Error::Waiting) => {
            page.waiting.push(section);
            Ok(None)
        }
        other => other,
    }
}

pub(crate) async fn view<B: Backend>(
    state: &Console<B>,
    actor: CheckContext,
    input: Input,
) -> Result<Page, Error> {
    input.validate()?;
    let lang = language(input.lang.as_deref())?;
    if let Some(selection) = input.remediation {
        state.check(actor, "game.player.read").await?;
        let mut page = Page::new(lang, "remediation");
        page.remediation = Some(View::new(lang, selection));
        return Ok(page);
    }
    if input.q.is_none() && input.character.is_none() {
        let can_search = state.check(actor, "game.player.read").await.is_ok();
        if !can_search {
            state.check(actor, "support.tickets.manage").await?;
        }
        let mut page = Page::new(lang, "players");
        page.search = can_search;
        if !can_search {
            page.remediation_label.clear();
        }
        for title in ["characters", "inventory", "sanctions"] {
            page.section(title, None);
        }
        return Ok(page);
    }
    state.check(actor, "game.player.read").await?;
    let mut page = Page::new(lang, "players");
    page.search = true;
    let dossier = input.character.is_some();
    let operation = if dossier {
        "player.character.get"
    } else {
        "player.search"
    };
    let has_input = dossier || input.q.is_some();
    let result = if has_input && state.backend.advertised(operation).await {
        read_snapshot(state, &mut page, actor, &input, operation, "characters").await?
    } else {
        None
    };
    if let Some(snapshot) = result {
        if snapshot.request_id.is_nil() {
            return Err(Error::Unavailable);
        }
        // One durable row for this view, regardless of how many sections it has.
        record_read(
            &state.pool,
            actor,
            snapshot.request_id,
            input.character.as_deref().unwrap_or("search"),
            operation,
        )
        .await?;
        page.source = format!(
            "{} · {} · {}",
            tr(lang, "game-source"),
            super::access::game_observation(lang, &snapshot.observed_at, snapshot.has_next_page),
            snapshot.request_id
        );
        if crate::control::Config::from_env().enabled
            && std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() == Ok("true")
            && let Some(rows) = &snapshot.characters
        {
            page.character_action_links = rows
                .iter()
                .take(100)
                .map(|row| {
                    (
                        format!("{} · {}", row.name, row.world),
                        super::character_actions::url(lang, &row.world, &row.id),
                    )
                })
                .collect();
        }
        if !dossier
            && let Some(rows) = &snapshot.characters
            && !rows.is_empty()
        {
            let can_open_dossier = state.backend.advertised("player.character.get").await;
            page.character_links = rows
                .iter()
                .take(100)
                .map(|c| {
                    let label = format!("{} · {} · {} · {}", c.id, c.name, c.world, c.level);
                    let target = Input {
                        lang: Some(lang.to_owned()),
                        character: Some(c.id.clone()),
                        world: Some(c.world.clone()),
                        ..Input::default()
                    };
                    let query = (can_open_dossier && target.validate().is_ok())
                        .then(|| serde_urlencoded::to_string(&target).ok())
                        .flatten();
                    (label, query)
                })
                .collect();
        } else {
            page.section(
            "characters",
            snapshot.characters.map(|rows| {
                rows.into_iter()
                    .take(100)
                    .map(|c| {
                        let base = format!("{} · {} · {} · {}", c.id, c.name, c.world, c.level);
                        if let Some(d) = c.dossier.filter(|_| dossier) {
                            format!("{base} · {}: {} · {}: {:?} · {}: {} · {}: {} · {}: {} · {}: {} · {}: {} · {}: {} · {}: {}",
                                tr(lang,"vocation"),d.vocation,tr(lang,"skills"),d.skills,
                                tr(lang,"position"),d.position,tr(lang,"online"),tr(lang,if d.online {"yes"} else {"no"}),
                                tr(lang,"premium"),tr(lang,if d.premium {"yes"} else {"no"}),tr(lang,"guild"),d.guild.unwrap_or_default(),
                                tr(lang,"house"),d.house.unwrap_or_default(),tr(lang,"bank"),d.bank_balance,tr(lang,"logins"),d.last_login_times.join(", "))
                        } else { base }
                    })
                    .collect()
            }),
        );
        }
        page.section("personal", Some(vec![tr(lang, "masked")]));
        let inventory = if dossier && state.backend.advertised("player.inventory.get").await {
            read_snapshot(
                state,
                &mut page,
                actor,
                &input,
                "player.inventory.get",
                "inventory",
            )
            .await
        } else {
            Ok(None)
        };
        match inventory {
            Ok(Some(snapshot)) if !snapshot.request_id.is_nil() => {
                record_read(
                    &state.pool,
                    actor,
                    snapshot.request_id,
                    input.character.as_deref().unwrap_or("search"),
                    "player.inventory.get",
                )
                .await?;
                let next_page = input.next_page(&snapshot, "player.inventory.get")?;
                let stash = snapshot.stash_balances;
                page.game_section(
                    "inventory",
                    snapshot.inventory.map(|rows| {
                        rows.into_iter()
                            .map(|i| {
                                format!(
                                    "{} · {} · {} · {}",
                                    i.instance_id, i.type_id, i.location, i.count
                                )
                            })
                            .chain(stash.into_iter().map(|balance| {
                                format!(
                                    "{} · {} · {}",
                                    tr(lang, "stash"),
                                    balance.type_id,
                                    balance.count
                                )
                            }))
                            .collect()
                    }),
                    next_page,
                    Some((&snapshot.observed_at, snapshot.has_next_page)),
                );
            }
            Ok(_) => page.section("inventory", None),
            Err(Error::Read(error @ super::GameReadError::CharacterOnline, _)) => {
                page.section("inventory", Some(vec![tr(lang, error.key())]));
            }
            Err(error) => return Err(error),
        }
        let sanctions = if dossier
            && state.backend.permitted(actor, "game.sanction.read").await
            && state.backend.advertised("sanction.list").await
        {
            if let Some(snapshot) = read_snapshot(
                state,
                &mut page,
                actor,
                &input,
                "sanction.list",
                "sanctions",
            )
            .await?
            .filter(|s| !s.request_id.is_nil())
            {
                record_read(
                    &state.pool,
                    actor,
                    snapshot.request_id,
                    input.character.as_deref().unwrap_or("search"),
                    "sanction.list",
                )
                .await?;
                let next_page = input.next_page(&snapshot, "sanction.list")?;
                Some((
                    snapshot.sanctions,
                    next_page,
                    Some((snapshot.observed_at, snapshot.has_next_page)),
                ))
            } else {
                None
            }
        } else {
            None
        };
        let (sanctions, next_page, observation) = sanctions.unwrap_or_default();
        page.game_section(
            "sanctions",
            sanctions.map(|rows| {
                rows.into_iter()
                    .map(|s| {
                        let kind = match s.kind.as_str() {
                            "warning" => "sanction-warning",
                            "notation" => "sanction-notation",
                            "namelock" => "sanction-namelock",
                            "ban" => "sanction-ban",
                            "mute" => "sanction-mute",
                            "jail" => "sanction-jail",
                            _ => "sanction-unknown",
                        };
                        format!(
                            "{} · {} · {}",
                            s.sanction_id,
                            tr(lang, kind),
                            tr(
                                lang,
                                if s.active {
                                    "sanction-active"
                                } else {
                                    "sanction-inactive"
                                }
                            )
                        )
                    })
                    .collect()
            }),
            next_page,
            observation
                .as_ref()
                .map(|(timestamp, partial)| (timestamp.as_str(), *partial)),
        );
    } else {
        // These reads start once the character is known, so they wait with it.
        if dossier && page.waiting.contains(&"characters") {
            if state.backend.advertised("player.inventory.get").await {
                page.waiting.push("inventory");
            }
            if state.backend.permitted(actor, "game.sanction.read").await
                && state.backend.advertised("sanction.list").await
            {
                page.waiting.push("sanctions");
            }
        }
        for title in ["characters", "inventory", "sanctions"] {
            page.section(title, None);
        }
    }
    Ok(page)
}
/// The route guard also admits support staff to the landing page. A permission
/// refusal made behind it is audited here, once, as the guard audits its own.
async fn audit_refusal<B: Backend, T>(
    state: &Console<B>,
    actor: CheckContext,
    path: &str,
    result: Result<T, Error>,
) -> Result<T, Error> {
    if matches!(result, Err(Error::Denied)) {
        crate::web::refusal(&state.pool, actor.account, path, None)
            .await
            .map_err(|_| Error::Unavailable)?;
    }
    result
}

pub(crate) async fn page<B: Backend>(
    State(state): State<Arc<Console<B>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    headers: axum::http::HeaderMap,
    enforcement: Option<Extension<super::enforcement::BrowserEnabled>>,
    Query(input): Query<Input>,
) -> Result<Response, Error> {
    if (input.q.is_some() || input.character.is_some()) && !super::trusted_navigation(&headers) {
        return Err(Error::Denied);
    }
    let mut input = input;
    if input.world.as_deref() == Some("") {
        input.world = None;
    }
    let lang = super::locale::select(input.lang.as_deref(), &headers).ok_or(Error::BadInput)?;
    input.lang = Some(lang.to_owned());
    let backend = if input.character.is_some() {
        state.backend.for_navigation(session.clone(), &headers)
    } else {
        state.backend.clone()
    };
    let scoped = Console {
        pool: state.pool.clone(),
        flags: state.flags,
        backend,
    };
    input
        .lang
        .get_or_insert_with(|| oteryn_web::negotiate(&headers).code().to_owned());
    let character = input.character.clone();
    let result = view(&scoped, actor, input).await;
    let mut page = audit_refusal(&state, actor, "/admin/console/players", result).await?;
    if let Some(character) = character {
        page.watchlisted =
            super::integrity::watch_badge(&state.pool, actor, &format!("character:{character}"))
                .await
                .label(lang);
    }
    page.navigation(&state, actor).await;
    if state.backend.approval_review()
        && state
            .check(actor, super::approvals::PERMISSION.as_str())
            .await
            .is_ok()
    {
        page.show_approvals();
    }
    if state.check(actor, "game.sanction.read").await.is_ok() {
        page.sanction_reviews = Some(tr(page.lang, "sanction-reviews"));
        if enforcement.is_some() {
            page.character_enforcement = Some(tr(page.lang, "character-enforcement"));
        }
    }
    if page.search && state.backend.advertised("player.search").await {
        page.search_worlds =
            crate::control::dispatch::player_search_worlds(&state.pool, None).await?;
        if page
            .search_worlds
            .as_ref()
            .is_none_or(|worlds| !worlds.is_empty())
        {
            page.csrf = session.csrf_token().await?;
        }
    }
    if !page.retries.is_empty() {
        page.retry_csrf = session.csrf_token().await?;
    }
    page.response()
}

#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub(super) struct SearchForm {
    q: String,
    lang: Option<String>,
    _csrf: String,
    world: Option<String>,
}

impl<'de> Deserialize<'de> for SearchForm {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::control::dispatch::enabled() {
            return Self::deserialize(deserializer);
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Legacy {
            q: String,
            lang: Option<String>,
            _csrf: String,
        }

        let Legacy { q, lang, _csrf } = Legacy::deserialize(deserializer)?;
        Ok(Self {
            q,
            lang,
            _csrf,
            world: None,
        })
    }
}

pub(super) async fn search<B: Backend>(
    State(state): State<Arc<Console<B>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    headers: axum::http::HeaderMap,
    axum::Form(form): axum::Form<SearchForm>,
) -> Result<axum::response::Redirect, Error> {
    let input = Input {
        q: Some(form.q),
        world: form.world,
        lang: Some(
            super::locale::select(form.lang.as_deref(), &headers)
                .ok_or(Error::BadInput)?
                .to_owned(),
        ),
        ..Input::default()
    };
    let query = serde_urlencoded::to_string(&input).map_err(|_| Error::BadInput)?;
    input.validate()?;
    let allowed = state.check(actor, "game.player.read").await;
    audit_refusal(&state, actor, "/admin/console/players", allowed).await?;
    let backend = state.backend.for_session(session);
    if backend.advertised("player.search").await {
        match backend.players(actor, &input, "player.search").await {
            Ok(_) | Err(Error::Waiting) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(axum::response::Redirect::to(&format!(
        "/admin/console/players?{query}"
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RetryForm {
    character: String,
    world: Option<String>,
    operation: String,
    request: String,
    lang: Option<String>,
    _csrf: String,
}

pub(super) async fn retry<B: Backend>(
    State(state): State<Arc<Console<B>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    axum::Form(form): axum::Form<RetryForm>,
) -> Result<axum::response::Redirect, Error> {
    let mut ids = form.request.split(':');
    let parse = |id: &str| id.parse::<Uuid>().map_err(|_| Error::BadInput);
    let request = parse(ids.next().ok_or(Error::BadInput)?)?;
    let source = |id: Option<&str>| id.filter(|id| !id.is_empty()).map(parse).transpose();
    let inventory_after = source(ids.next())?;
    let sanctions_after = source(ids.next())?;
    if ids.next().is_some() {
        return Err(Error::BadInput);
    }
    let operation = match form.operation.as_str() {
        "player.character.get" => "player.character.get",
        "player.inventory.get" => "player.inventory.get",
        "sanction.list" => "sanction.list",
        _ => return Err(Error::BadInput),
    };
    let input = Input {
        remediation: None,
        q: None,
        lang: form.lang,
        character: Some(form.character),
        world: form.world,
        inventory_after,
        sanctions_after,
    };
    input.validate()?;
    let allowed = state.check(actor, "game.player.read").await;
    audit_refusal(&state, actor, "/admin/console/players/retry", allowed).await?;
    let query = serde_urlencoded::to_string(&input).map_err(|_| Error::BadInput)?;
    let result = state
        .backend
        .for_session(session)
        .retry_player_query(actor, &input, operation, request)
        .await;
    audit_refusal(&state, actor, "/admin/console/players/retry", result).await?;
    Ok(axum::response::Redirect::to(&format!(
        "/admin/console/players?{query}"
    )))
}

#[cfg(test)]
#[path = "players_tests.rs"]
pub(super) mod tests;
