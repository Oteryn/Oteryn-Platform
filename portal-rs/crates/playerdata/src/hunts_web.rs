//! SSR owner routes. Authentication is resolved by the shared browser middleware.
use super::journal::{Hunt, Journal, PartySegment};
use super::store::Repository;
use super::{Error, Filter, Flags, Pricing, Session, Unpriced, compare, split_party, valuation};
use super::{prices, v7};
use crate::pricing::{
    gold,
    view::{ViewPrices, parse},
};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_web::session::{BrowserSession, SessionLayer};
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[derive(Clone)]
struct Web {
    journal: Journal,
    projected: Option<Repository>,
    flags: Flags,
    prices: Arc<dyn Pricing>,
}

/// Mount the owner views over the reconciled projection API for embedded callers.
pub fn router(pool: PgPool, flags: Flags, prices: Arc<dyn Pricing>) -> Router {
    let projected = Some(Repository::new(pool.clone(), flags));
    mount(
        Journal {
            pool,
            source: String::new(),
        },
        projected,
        flags,
        prices,
    )
}

pub(super) fn mount(
    journal: Journal,
    projected: Option<Repository>,
    flags: Flags,
    prices: Arc<dyn Pricing>,
) -> Router {
    let sessions = SessionLayer::new(journal.pool.clone());
    let mut app = Router::new()
        .route("/{lang}/account/hunts", get(index))
        .route("/{lang}/account/hunts/compare", get(comparison))
        .route(
            "/{lang}/account/hunts/journal/{character}",
            get(drop_journal),
        )
        .route("/{lang}/account/hunts/{id}", get(detail))
        .route(
            "/{lang}/account/hunts/{id}/share",
            get(private_link).post(share),
        )
        .with_state(Web {
            journal,
            projected,
            flags,
            prices,
        })
        .route_layer(middleware::from_fn_with_state(
            sessions,
            oteryn_web::session::middleware,
        ))
        .route_layer(middleware::from_fn(
            move |request: axum::extract::Request, next: Next| async move {
                if !flags.read
                    || request.method() == axum::http::Method::POST
                        && request.uri().path().ends_with("/share")
                {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                } else {
                    next.run(request).await
                }
            },
        ));
    if flags.read {
        app = app.route("/static/playerdata/hunts.css", get(styles));
    }
    app.layer(middleware::from_fn(private_headers))
}

pub fn configured_router(pool: PgPool) -> Router {
    configured_router_from(
        pool,
        |key| std::env::var(key).ok(),
        crate::sessions::party_privacy_accepted(),
    )
}

pub(crate) fn configured_router_from(
    pool: PgPool,
    get: impl Fn(&str) -> Option<String>,
    party: bool,
) -> Router {
    let settings = crate::sessions::Settings::from_lookup(&get);
    mount(
        Journal {
            pool,
            source: settings.source,
        },
        None,
        Flags {
            read: get("OTERYN_PLAYERDATA_HUNTS_READ").as_deref() == Some("true"),
            party,
        },
        Arc::new(Unpriced),
    )
}
impl Web {
    async fn read(
        &self,
        account: Uuid,
        now: i64,
        filter: &Filter,
        ids: &[Uuid],
    ) -> Result<Vec<Hunt>, Error> {
        let Some(projected) = &self.projected else {
            return self.journal.read(account, now, filter, ids).await;
        };
        let mut sessions = Vec::new();
        for id in ids {
            sessions.push(projected.detail(account, now, *id).await?);
        }
        Ok(Self::projected_hunts(sessions))
    }

    fn projected_hunts(sessions: Vec<Session>) -> Vec<Hunt> {
        sessions
            .into_iter()
            .map(|session| {
                let parties = session
                    .party
                    .iter()
                    .map(|party| PartySegment {
                        started_at: session.started_at,
                        ended_at: session.ended_at,
                        ledger: party.clone(),
                    })
                    .collect();
                Hunt {
                    session,
                    catalogue: None,
                    parties,
                    drops: None,
                }
            })
            .collect()
    }

    async fn list(
        &self,
        account: Uuid,
        now: i64,
        filter: &Filter,
    ) -> Result<(Vec<Hunt>, Option<i64>), Error> {
        let (hunts, more, size) = if let Some(projected) = &self.projected {
            let (sessions, more) = projected.list_page(account, now, filter).await?;
            (
                Self::projected_hunts(sessions),
                more,
                super::PROJECTED_PAGE_SIZE,
            )
        } else {
            let (hunts, more) = self.journal.read_page(account, now, filter, &[]).await?;
            (hunts, more, super::JOURNAL_PAGE_SIZE)
        };
        let next = filter.offset.unwrap_or_default() + size;
        Ok((
            hunts,
            (more && next <= super::MAX_HUNT_OFFSET).then_some(next),
        ))
    }
}
async fn private_headers(request: axum::extract::Request, next: Next) -> Response {
    let stylesheet = request.uri().path() == "/static/playerdata/hunts.css";
    let mut response = next.run(request).await;
    let cache = if stylesheet && response.status().is_success() {
        "public, max-age=300, must-revalidate"
    } else {
        "private, no-store"
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(cache),
    );
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static("default-src 'none'; style-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    response
}
fn status(error: Error) -> StatusCode {
    match error {
        Error::Unavailable | Error::Storage => StatusCode::SERVICE_UNAVAILABLE,
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Invalid => StatusCode::BAD_REQUEST,
    }
}
fn now() -> Result<i64, StatusCode> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .as_secs();
    i64::try_from(seconds).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
async fn owner(state: &Web, lang: &str, session: &BrowserSession) -> Result<Uuid, Box<Response>> {
    if !state.flags.read {
        return Err(Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()));
    }
    if !matches!(lang, "pl" | "en") {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    }
    session.account_id().await.ok_or_else(|| {
        Box::new(
            (
                StatusCode::SEE_OTHER,
                [(header::LOCATION, format!("/{lang}/login"))],
            )
                .into_response(),
        )
    })
}
fn text(lang: &str, id: &str) -> String {
    let source = if lang == "pl" {
        include_str!("../../../templates/playerdata/pl.ftl")
    } else {
        include_str!("../../../templates/playerdata/en.ftl")
    };
    let Ok(resource) = FluentResource::try_new(source.to_owned()) else {
        return String::new();
    };
    let Ok(locale) = lang.parse() else {
        return String::new();
    };
    let mut bundle = FluentBundle::new(vec![locale]);
    if bundle.add_resource(resource).is_err() {
        return String::new();
    }
    let Some(pattern) = bundle.get_message(id).and_then(|m| m.value()) else {
        return String::new();
    };
    bundle
        .format_pattern(pattern, None, &mut Vec::new())
        .into_owned()
}
#[derive(Debug)]
struct Line {
    label: String,
    value: String,
}
#[derive(Debug)]
struct Card {
    id: Uuid,
    lines: Vec<Line>,
    drops: Vec<String>,
    journal: bool,
}
#[derive(Template)]
#[template(path = "playerdata/hunts.html", config = "src/hunts.askama.toml")]
struct Page {
    lang: String,
    title: String,
    page_size: Option<i64>,
    state: String,
    first: String,
    second: String,
    drop_history: String,
    private_link: String,
    price_label: String,
    price_help: String,
    price_amounts: String,
    back: String,
    empty: String,
    unavailable: String,
    character: String,
    offset: String,
    next_label: String,
    next_page: Option<String>,
    place: String,
    from: String,
    until: String,
    party: String,
    apply: String,
    all: String,
    yes: String,
    no: String,
    details: String,
    compare: String,
    split: String,
    cards: Vec<Card>,
}
fn page(
    lang: &str,
    cards: Vec<Card>,
    page_size: Option<i64>,
    state: &str,
    price_amounts: String,
    next_page: Option<String>,
) -> Response {
    let page = Page {
        lang: lang.to_owned(),
        title: text(lang, "title"),
        page_size,
        state: text(lang, state),
        first: text(lang, "compare-first"),
        second: text(lang, "compare-second"),
        drop_history: text(lang, "drop-history"),
        private_link: text(lang, "private-link"),
        price_label: text(lang, "custom-prices"),
        price_help: text(lang, "custom-prices-help"),
        price_amounts,
        back: text(lang, "back"),
        empty: text(lang, "drops-empty"),
        unavailable: text(lang, "derived"),
        character: text(lang, "character"),
        offset: text(lang, "offset"),
        next_label: text(lang, "hunts-next-page"),
        next_page,
        place: text(lang, "place"),
        from: text(lang, "from"),
        until: text(lang, "until"),
        party: text(lang, "party"),
        apply: text(lang, "apply"),
        all: text(lang, "all"),
        yes: text(lang, "yes"),
        no: text(lang, "no"),
        details: text(lang, "details"),
        compare: text(lang, "compare"),
        split: text(lang, "split-note"),
        cards,
    };
    match page.render() {
        Ok(html) => Html(html).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
fn priced_line(lang: &str, name: &str, quantity: i64, quote: Option<super::Quote>) -> String {
    let estimate = quote
        .filter(|q| gold(q.unit_gold) && !q.provenance.is_empty())
        .map_or_else(
            || text(lang, "missing-price"),
            |q| {
                format!(
                    "{} {} · {}",
                    i128::from(q.unit_gold) * i128::from(quantity),
                    text(lang, "gold"),
                    q.provenance
                )
            },
        );
    format!("{name}: {quantity} · {estimate}")
}

#[test]
fn qualified_price_hunt_marks_missing_provenance() {
    let quote = |provenance: &str| {
        Some(super::Quote {
            unit_gold: 10,
            provenance: provenance.into(),
        })
    };
    assert_eq!(
        priced_line("en", "item:ruby", 3, quote("NPC offer")),
        "item:ruby: 3 · 30 gold · NPC offer"
    );
    assert_eq!(
        priced_line("en", "item:ruby", 3, quote("")),
        "item:ruby: 3 · Missing price"
    );
    assert_eq!(
        priced_line("en", "item:ruby", 3, None),
        "item:ruby: 3 · Missing price"
    );
}

fn card(lang: &str, hunt: &Hunt, prices: &dyn Pricing, flags: Flags, full: bool) -> Card {
    let session = &hunt.session;
    let mut lines = Vec::new();
    let mut add = |label: &str, value: String| {
        lines.push(Line {
            label: text(lang, label),
            value,
        })
    };
    add("session", session.session_id.to_string());
    add("character", session.character_id.to_string());
    add("from", session.started_at.to_string());
    add("until", session.ended_at.to_string());
    add("duration", session.duration_seconds.to_string());
    add("experience", session.experience_gained.to_string());
    add("loss", session.experience_lost.to_string());
    add(
        "experience-rate",
        session
            .experience_per_hour()
            .map_or_else(|| text(lang, "unavailable"), |n| n.to_string()),
    );
    for (label, rows) in [
        ("place", &session.places),
        ("loot", &session.loot),
        ("supplies", &session.supplies),
        ("kills", &session.monsters_killed),
    ] {
        for (key, amount) in rows {
            let name = if key.is_empty() {
                text(lang, "unavailable")
            } else {
                key.clone()
            };
            let line = if matches!(label, "loot" | "supplies") {
                priced_line(
                    lang,
                    &name,
                    *amount,
                    prices.quote_for(key, session.character_id, label == "supplies"),
                )
            } else {
                format!("{name}: {amount}")
            };
            add(label, line);
        }
    }
    for (label, rows) in [
        ("dealt", &session.damage_dealt),
        ("taken", &session.damage_taken),
    ] {
        for row in rows {
            let source = match row.source_kind {
                super::Source::SelfActor => "self",
                super::Source::Monster => "monster",
                super::Source::Player => "player",
                super::Source::Environment => "environment",
                super::Source::Unknown => "unknown",
            };
            add(
                label,
                format!(
                    "{} / {} / {}: {}",
                    row.damage_type_key,
                    text(lang, source),
                    row.source_key.as_deref().unwrap_or("—"),
                    row.amount
                ),
            );
        }
    }
    add("healing-done", session.healing_done.to_string());
    add("healing-received", session.healing_received.to_string());
    if let Some(value) = valuation(session, prices) {
        add("loot-value", value.loot.to_string());
        add("supplies-value", value.supplies.to_string());
        add("balance", value.balance.to_string());
        add(
            "profit-rate",
            value
                .profit_per_hour
                .map_or_else(|| text(lang, "unavailable"), |n| n.to_string()),
        );
        add(
            "provenance",
            value.provenance.into_iter().collect::<Vec<_>>().join(", "),
        );
    } else {
        for label in ["loot-value", "supplies-value", "balance", "profit-rate"] {
            add(label, text(lang, "unavailable"));
        }
    }
    if full && flags.party {
        for segment in &hunt.parties {
            let party = &segment.ledger;
            add(
                "party-interval",
                format!("{} – {}", segment.started_at, segment.ended_at),
            );
            for (slot, loot) in &party.members {
                let owner = if *slot == party.subject_slot {
                    text(lang, "your-slot")
                } else {
                    String::new()
                };
                add(
                    "party-slot",
                    format!("{slot} {owner}").trim_end().to_owned(),
                );
                for (key, quantity) in loot {
                    add(
                        "loot",
                        priced_line(
                            lang,
                            key,
                            *quantity,
                            prices.quote(key, session.character_id),
                        ),
                    );
                }
            }
            match split_party(party, session.character_id, prices) {
                Ok(transfers) if transfers.is_empty() => add("transfer", text(lang, "settled")),
                Ok(transfers) => {
                    for transfer in transfers {
                        add(
                            "transfer",
                            format!(
                                "{} → {}: {}",
                                transfer.from_slot, transfer.to_slot, transfer.gold
                            ),
                        );
                    }
                }
                Err(_) => add("transfer", text(lang, "unavailable")),
            }
        }
    }
    Card {
        id: session.session_id,
        lines,
        journal: hunt.drops.is_some(),
        drops: hunt
            .drops
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|drop| {
                let unknown = text(lang, "unavailable");
                format!(
                    "{} × {} · {} · {} · {} · {}",
                    drop.quantity,
                    drop.item_key,
                    drop.occurred_at,
                    drop.place_key.as_deref().unwrap_or(&unknown),
                    drop.monster_key.as_deref().unwrap_or(&unknown),
                    drop.rarity_rule_key
                )
            })
            .collect(),
    }
}

async fn index(
    State(state): State<Web>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
    query: Result<Query<Filter>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let account = match owner(&state, &lang, &session).await {
        Ok(id) => id,
        Err(r) => return *r,
    };
    let filter = match query {
        Ok(Query(f)) => f,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let now = match now() {
        Ok(n) => n,
        Err(e) => return e.into_response(),
    };
    let page_size = Some(if state.projected.is_some() {
        super::PROJECTED_PAGE_SIZE
    } else {
        super::JOURNAL_PAGE_SIZE
    });
    match state.list(account, now, &filter).await {
        Ok((hunts, next)) => page(
            &lang,
            hunts
                .iter()
                .map(|hunt| card(&lang, hunt, state.prices.as_ref(), state.flags, false))
                .collect(),
            page_size,
            if hunts.is_empty() {
                "unavailable"
            } else {
                "applied-prefix"
            },
            String::new(),
            next.map(|offset| next_page_query(&filter, offset)),
        ),
        Err(Error::Unavailable) => page(
            &lang,
            Vec::new(),
            page_size,
            "unavailable",
            String::new(),
            None,
        ),
        Err(error) => status(error).into_response(),
    }
}

fn next_page_query(filter: &Filter, offset: i64) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("offset", &offset.to_string());
    for (key, value) in [
        ("character", filter.character.map(|id| id.to_string())),
        ("place", filter.place.clone()),
        ("from", filter.from.map(|value| value.to_string())),
        ("until", filter.until.map(|value| value.to_string())),
        ("party", filter.party.map(|value| value.to_string())),
    ] {
        if let Some(value) = value {
            query.append_pair(key, &value);
        }
    }
    query.finish()
}

async fn drop_journal(
    State(state): State<Web>,
    Path((lang, character)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
) -> Response {
    let account = match owner(&state, &lang, &session).await {
        Ok(id) => id,
        Err(response) => return *response,
    };
    let now = match now() {
        Ok(now) => now,
        Err(error) => return error.into_response(),
    };
    let filter = Filter {
        character: Some(character),
        ..Filter::default()
    };
    let unavailable =
        || (StatusCode::SERVICE_UNAVAILABLE, text(&lang, "unavailable")).into_response();
    // The embedded projected-hunt repository carries no qualified drop evidence.
    let hunts = match state.journal.read(account, now, &filter, &[]).await {
        Ok(hunts) => hunts,
        Err(Error::Unavailable | Error::Storage) => return unavailable(),
        Err(error) => return status(error).into_response(),
    };
    let language = if lang == "pl" {
        crate::drops::Language::Polish
    } else {
        crate::drops::Language::English
    };
    match crate::drops::journal_page(hunts, state.prices.as_ref(), language) {
        Ok(html) => Html(html).into_response(),
        Err(_) => unavailable(),
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DetailQuery {
    #[serde(default)]
    prices: Option<String>,
}

async fn detail(
    State(state): State<Web>,
    Path((lang, id)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
    query: Result<Query<DetailQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let account = match owner(&state, &lang, &session).await {
        Ok(id) => id,
        Err(r) => return *r,
    };
    let raw = match query {
        Ok(Query(q)) => q.prices.unwrap_or_default(),
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let quotes = match parse(&raw) {
        Ok(quotes) => quotes,
        Err(error) => return status(error).into_response(),
    };
    let now = match now() {
        Ok(n) => n,
        Err(e) => return e.into_response(),
    };
    match state.read(account, now, &Filter::default(), &[id]).await {
        Ok(mut hunts) => {
            let [hunt] = hunts.as_mut_slice() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if !state.flags.party {
                hunt.parties.clear();
            }
            let prices = prices::Prices::for_hunt(
                &state.journal.pool,
                hunt,
                &quotes,
                state.prices.as_ref(),
                &ViewPrices {
                    world_enabled: oteryn_world::configured_world_enabled(),
                    bazaar_enabled: std::env::var("OTERYN_BAZAAR_ENABLED").as_deref() == Ok("true"),
                    custom: text(&lang, "custom-provenance"),
                    npc: text(&lang, "npc-provenance"),
                    bazaar: text(&lang, "bazaar-provenance"),
                },
            )
            .await;
            page(
                &lang,
                vec![card(&lang, hunt, &prices, state.flags, true)],
                None,
                "applied-prefix",
                raw,
                None,
            )
        }
        Err(error) => status(error).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    ids: Option<String>,
    first: Option<Uuid>,
    second: Option<Uuid>,
}
impl Selection {
    fn ids(self) -> Result<Vec<Uuid>, Error> {
        let ids = match (self.ids, self.first, self.second) {
            (Some(ids), None, None) if ids.len() <= 8 * 37 => ids
                .split(',')
                .map(|id| Uuid::parse_str(id).map_err(|_| Error::Invalid))
                .collect::<Result<Vec<_>, _>>()?,
            (None, Some(first), Some(second)) => vec![first, second],
            _ => return Err(Error::Invalid),
        };
        if !(2..=8).contains(&ids.len()) || ids.iter().any(|id| !v7(*id)) {
            return Err(Error::Invalid);
        }
        Ok(ids)
    }
}
async fn comparison(
    State(state): State<Web>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
    query: Result<Query<Selection>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let account = match owner(&state, &lang, &session).await {
        Ok(id) => id,
        Err(r) => return *r,
    };
    let ids = match query.ok().and_then(|Query(q)| q.ids().ok()) {
        Some(ids) => ids,
        None => return StatusCode::BAD_REQUEST.into_response(),
    };
    let now = match now() {
        Ok(n) => n,
        Err(e) => return e.into_response(),
    };
    let hunts = match state.read(account, now, &Filter::default(), &ids).await {
        Ok(hunts) => hunts,
        Err(error) => return status(error).into_response(),
    };
    let sessions: Vec<Session> = hunts.iter().map(|hunt| hunt.session.clone()).collect();
    if let Err(error) = compare(&sessions, state.prices.as_ref()) {
        return status(error).into_response();
    }
    page(
        &lang,
        hunts
            .iter()
            .map(|hunt| card(&lang, hunt, state.prices.as_ref(), state.flags, false))
            .collect(),
        None,
        "comparison-results",
        String::new(),
        None,
    )
}

async fn private_link(
    State(state): State<Web>,
    Path((lang, id)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
) -> Response {
    let account = match owner(&state, &lang, &session).await {
        Ok(id) => id,
        Err(r) => return *r,
    };
    let now = match now() {
        Ok(n) => n,
        Err(e) => return e.into_response(),
    };
    if state.projected.is_some() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match state.read(account, now, &Filter::default(), &[id]).await {
        Ok(_) => {
            axum::response::Redirect::to(&format!("/{lang}/account/hunts/{id}")).into_response()
        }
        Err(error) => status(error).into_response(),
    }
}

/// G-9 v1 permits only owner navigation.
async fn share() -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

/// Mount under the existing staff guard. This page reports configuration only.
pub fn status_router() -> Router {
    Router::new()
        .route("/admin/hunt-journal", get(operator_status))
        .layer(middleware::from_fn(private_headers))
}

#[derive(Template)]
#[template(path = "playerdata/hunt_status.html", config = "src/hunts.askama.toml")]
struct OperatorPage<'a> {
    lang: &'a str,
    title: String,
    rows: Vec<Line>,
    note: String,
}

async fn operator_status(chrome: Option<Extension<oteryn_ui::Chrome>>) -> Response {
    let lang = chrome
        .as_ref()
        .map_or("pl", |Extension(chrome)| chrome.lang.as_str());
    let settings = crate::sessions::Settings::from_lookup(|key| std::env::var(key).ok());
    let page = OperatorPage {
        lang,
        title: text(lang, "operator-title"),
        rows: [
            ("operator-ingest", settings.ingest),
            ("operator-replay", settings.commands),
            ("operator-source", !settings.source.is_empty()),
            ("operator-party", crate::sessions::party_privacy_accepted()),
            (
                "operator-peer",
                std::env::var(crate::sessions::IDENTITY).is_ok_and(|s| !s.is_empty()),
            ),
            (
                "title",
                std::env::var("OTERYN_PLAYERDATA_HUNTS_READ").as_deref() == Ok("true"),
            ),
        ]
        .into_iter()
        .map(|(label, enabled)| Line {
            label: text(lang, label),
            value: text(lang, if enabled { "yes" } else { "no" }),
        })
        .collect(),
        note: text(lang, "operator-note"),
    };
    match page.render() {
        Ok(html) => Html(html).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn styles() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../../../templates/playerdata/hunts.css"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hunt_styles_are_cacheable_without_a_browser_session()
    -> Result<(), Box<dyn std::error::Error>> {
        use tower::ServiceExt;

        let pool = PgPool::connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        let response = router(
            pool,
            Flags {
                read: true,
                party: false,
            },
            Arc::new(Unpriced),
        )
        .oneshot(
            axum::http::Request::get("/static/playerdata/hunts.css")
                .body(axum::body::Body::empty())?,
        )
        .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/css; charset=utf-8"
        );
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=300, must-revalidate"
        );
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        Ok(())
    }

    #[tokio::test]
    async fn localized_pages_escape_untrusted_values() -> Result<(), Box<dyn std::error::Error>> {
        for (lang, title) in [
            ("en", "Hunt session analyzer"),
            ("pl", "Analizator sesji polowania"),
        ] {
            let cards = vec![Card {
                id: Uuid::now_v7(),
                drops: Vec::new(),
                journal: true,
                lines: vec![
                    Line {
                        label: text(lang, "provenance"),
                        value: "<script>alert(1)</script>".into(),
                    },
                    Line {
                        label: text(lang, "place"),
                        value: "place:".to_owned() + &"x".repeat(500),
                    },
                ],
            }];
            let response = page(
                lang,
                cards,
                Some(crate::hunts::JOURNAL_PAGE_SIZE),
                "applied-prefix",
                String::new(),
                None,
            );
            let html = String::from_utf8(
                axum::body::to_bytes(response.into_body(), 1024 * 1024)
                    .await?
                    .to_vec(),
            )?;
            assert!(html.contains(title));
            assert!(!html.contains("<script>"));
            assert!(html.contains("&#60;script&#62;") || html.contains("&lt;script&gt;"));
            if let Ok(directory) = std::env::var("PORTAL_HUNT_RENDER_DIR") {
                std::fs::write(
                    std::path::Path::new(&directory).join(format!("hunts-{lang}.html")),
                    html,
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "drops/web_tests.rs"]
mod drops_web_tests;
