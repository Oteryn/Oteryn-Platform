use super::{Language, localized, render};
use crate::{
    commerce::audit_change::CommerceAudit,
    rbac::{CheckContext, MutationAuthorization, Permission},
    staff_actions::{self, Action, Error, Guard, StepUp},
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Query, State, rejection::FormRejection},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_store::catalog::{Catalog, Offer};
use oteryn_ui::Chrome;
use oteryn_web::{csrf::Verified, session::BrowserSession};
use serde::Deserialize;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// Browser checkout availability and the unit kinds it can deliver, as the Store sees them.
#[derive(Clone)]
struct BrowserCheckout {
    enabled: bool,
    unit_kinds: Vec<String>,
}

pub fn staging(pool: PgPool, get_config: impl Fn(&str) -> Option<String>) -> Router {
    let enabled = |name| get_config(name).as_deref() == Some("true");
    let settings = oteryn_store::purchase::Settings::from_lookup(&get_config);
    // The Store only mounts purchases when the LCFA roster authority can check targets.
    let roster_available = enabled("OTERYN_LCFA_ENABLED")
        && get_config("OTERYN_LCFA_SOURCE_AUTHORITY")
            .is_some_and(|authority| !authority.is_empty());
    let premium_enabled = enabled("OTERYN_PREMIUM_ENABLED");
    // Mirrors the Store's unit-kind gate: items always, Premium Time only with Premium enabled.
    let unit_kinds = settings
        .enabled_unit_kinds
        .iter()
        .filter(|kind| match kind.as_str() {
            "ITEM" => true,
            "PREMIUM_TIME" => premium_enabled,
            _ => false,
        })
        .cloned()
        .collect();
    let checkout = BrowserCheckout {
        enabled: enabled("OTERYN_SHOP_ENABLED") && settings.valid() && roster_available,
        unit_kinds,
    };
    Router::new()
        .route("/admin/store-catalog", get(offers).post(stage))
        .route_layer(Extension(checkout))
        .with_state(pool)
}

pub fn activation(pool: PgPool) -> Router {
    Router::new()
        .route("/admin/store-activation", get(revisions).post(activate))
        .with_state(pool)
}

#[derive(Template)]
#[template(
    path = "commerce/panels/catalog.html",
    config = "src/commerce/askama.toml"
)]
struct Page {
    chrome: Chrome,
    title: &'static str,
    csrf: String,
    current: String,
    generation: i64,
    offers: Vec<Offer>,
    proposals: Vec<(String, i64)>,
    offer_proposals: Vec<(String, String, i64)>,
    revisions: Vec<Comparison>,
    next_revision: Option<String>,
    activation: bool,
    browser_checkout_enabled: bool,
    checkout_unit_kinds: Vec<String>,
}

impl Page {
    fn browser_checkout_allows(&self, offer: &Offer) -> bool {
        self.browser_checkout_enabled
            && offer.available()
            && !offer.units.is_empty()
            && offer
                .units
                .iter()
                .all(|unit| self.checkout_unit_kinds.contains(&unit.unit_kind))
    }
}

struct Comparison {
    revision: String,
    changes: Vec<PriceChange>,
    // "new" requests approval, a UUID approves a specific request, and None is read-only.
    request: Option<String>,
}

struct PriceChange {
    offer: String,
    before: String,
    after: String,
}

const CURRENT: &str = "SELECT catalog_revision FROM store_active_catalog WHERE id=1";
const GENERATION: &str =
    "SELECT COALESCE(max(activation_sequence),0) FROM store_catalog_activations";
const DOCUMENT: &str =
    "SELECT canonical_bytes FROM store_price_list_imports WHERE catalog_revision=$1";
const REVISION_PAGE_SIZE: usize = 10;

fn parse(bytes: &[u8]) -> Result<Catalog, Error> {
    Catalog::parse(bytes).map_err(|_| Error::Unavailable)
}

async fn offers(
    State(pool): State<PgPool>,
    Extension(chrome): Extension<Chrome>,
    Extension(session): Extension<BrowserSession>,
    Extension(checkout): Extension<BrowserCheckout>,
    Query(query): Query<Language>,
) -> Response {
    let chrome = localized(chrome, query.lang.as_deref());
    match offer_page(&pool, &session, chrome.clone(), checkout).await {
        Ok(page) => render(&page),
        Err(error) => error.response(&chrome),
    }
}

async fn offer_page(
    pool: &PgPool,
    session: &BrowserSession,
    chrome: Chrome,
    checkout: BrowserCheckout,
) -> Result<Page, Error> {
    let csrf = session.csrf_token().await.map_err(|_| Error::Unavailable)?;
    let current: Option<String> = sqlx::query_scalar(CURRENT).fetch_one(pool).await?;
    let offers = if let Some(revision) = &current {
        let bytes: Vec<u8> = sqlx::query_scalar(DOCUMENT)
            .bind(revision)
            .fetch_one(pool)
            .await?;
        parse(&bytes)?.offers().to_vec()
    } else {
        vec![]
    };
    let proposals = sqlx::query_as(
        "SELECT offer_key,unit_price FROM store_price_proposals WHERE base_revision=$1
         ORDER BY proposed_at DESC,offer_key,unit_price LIMIT 25",
    )
    .bind(&current)
    .fetch_all(pool)
    .await?;
    let offer_proposals = sqlx::query_as(
        "SELECT offer_key,source_offer_key,unit_price FROM store_offer_proposals
         WHERE base_revision=$1 ORDER BY proposed_at DESC,proposal_revision LIMIT 25",
    )
    .bind(&current)
    .fetch_all(pool)
    .await?;
    Ok(Page {
        chrome,
        title: "commerce-catalog",
        csrf,
        current: current.unwrap_or_default(),
        generation: 0,
        offers,
        proposals,
        offer_proposals,
        revisions: vec![],
        next_revision: None,
        activation: false,
        browser_checkout_enabled: checkout.enabled,
        checkout_unit_kinds: checkout.unit_kinds,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionQuery {
    lang: Option<String>,
    before: Option<String>,
}

async fn revisions(
    State(pool): State<PgPool>,
    Extension(chrome): Extension<Chrome>,
    Extension(session): Extension<BrowserSession>,
    Extension(actor): Extension<CheckContext>,
    Query(query): Query<RevisionQuery>,
) -> Response {
    let chrome = localized(chrome, query.lang.as_deref());
    let before = query.before.as_deref();
    if before.is_some_and(|revision| !revision_valid(revision)) {
        return Error::Invalid.response(&chrome);
    }
    match revision_page(&pool, &session, actor.account, chrome.clone(), before).await {
        Ok(page) => render(&page),
        Err(error) => error.response(&chrome),
    }
}

async fn revision_page(
    pool: &PgPool,
    session: &BrowserSession,
    actor: Uuid,
    chrome: Chrome,
    cursor: Option<&str>,
) -> Result<Page, Error> {
    let csrf = session.csrf_token().await.map_err(|_| Error::Unavailable)?;
    let (current, generation): (Option<String>, i64) = sqlx::query_as(
        "SELECT catalog_revision,(SELECT COALESCE(max(activation_sequence),0)
         FROM store_catalog_activations) FROM store_active_catalog WHERE id=1",
    )
    .fetch_one(pool)
    .await?;
    // Keep pending approvals first and use the same ordering for the cursor.
    let mut rows = sqlx::query_as::<_, (String, Vec<u8>, Option<Uuid>, Option<Uuid>)>(
        r#"WITH revisions AS NOT MATERIALIZED (
               SELECT i.catalog_revision,i.canonical_bytes,i.created_at,i.imported_by,r.request_id,r.requested_by,
                      (r.request_id IS NOT NULL) AS pending
               FROM store_price_list_imports i
               LEFT JOIN store_catalog_browser_activation_requests r
                 ON r.catalog_revision=i.catalog_revision AND r.generation=$2
                 AND r.previous_revision IS NOT DISTINCT FROM $1
           )
           SELECT catalog_revision,canonical_bytes,request_id,requested_by FROM revisions
           WHERE catalog_revision IS DISTINCT FROM $1
             AND imported_by <> $5
             AND position(convert_to('"schema":"OTERYN_STORE_RUNTIME_CATALOGUE/v1"','UTF8')
                          IN canonical_bytes)>0
             AND ($3::text IS NULL OR (pending,created_at,catalog_revision) < (
                 SELECT pending,created_at,catalog_revision FROM revisions WHERE catalog_revision=$3
             ))
           ORDER BY pending DESC,created_at DESC,catalog_revision DESC LIMIT $4"#,
    )
    .bind(&current)
    .bind(generation)
    .bind(cursor)
    .bind((REVISION_PAGE_SIZE + 1) as i64)
    .bind(actor)
    .fetch_all(pool)
    .await?;
    let has_older = rows.len() > REVISION_PAGE_SIZE;
    rows.truncate(REVISION_PAGE_SIZE);
    // Use the last candidate even when verification keeps it off the page.
    let next_revision = rows
        .last()
        .filter(|_| has_older)
        .map(|(revision, ..)| revision.clone());
    let before = if let Some(revision) = &current {
        let bytes: Vec<u8> = sqlx::query_scalar(DOCUMENT)
            .bind(revision)
            .fetch_one(pool)
            .await?;
        parse(&bytes)?
            .offers()
            .iter()
            .map(|offer| (offer.offer_key.clone(), offer.unit_price.clone()))
            .collect()
    } else {
        std::collections::BTreeMap::new()
    };
    let mut revisions = Vec::new();
    for (revision, bytes, request, requester) in rows {
        if !Catalog::verified_game_import(&bytes, &revision) {
            continue;
        }
        let prices: Vec<(String, String)> = sqlx::query_as(
            "SELECT offer_key,unit_price::text FROM store_offers WHERE catalog_revision=$1 ORDER BY offer_key",
        ).bind(&revision).fetch_all(pool).await?;
        let mut remaining = before.clone();
        let mut changes = Vec::new();
        for (offer, after) in prices {
            let previous = remaining.remove(&offer).unwrap_or_default();
            if previous != after {
                changes.push(PriceChange {
                    offer,
                    before: previous,
                    after,
                });
            }
        }
        changes.extend(remaining.into_iter().map(|(offer, before)| PriceChange {
            offer,
            before,
            after: String::new(),
        }));
        let request = if requester == Some(actor) {
            None
        } else {
            Some(request.map_or_else(|| "new".to_owned(), |id| id.to_string()))
        };
        revisions.push(Comparison {
            revision,
            changes,
            request,
        });
    }
    Ok(Page {
        chrome,
        title: "commerce-activation",
        csrf,
        current: current.unwrap_or_default(),
        generation,
        offers: vec![],
        proposals: vec![],
        offer_proposals: vec![],
        revisions,
        next_revision,
        activation: true,
        browser_checkout_enabled: false,
        checkout_unit_kinds: vec![],
    })
}

#[derive(Deserialize)]
struct Stage {
    current: String,
    offer: String,
    new_offer: Option<String>,
    price: i64,
    reason: String,
}

#[derive(Deserialize)]
struct Activate {
    current: String,
    revision: String,
    generation: i64,
    request: String,
    reason: String,
}

#[derive(Debug, PartialEq, Eq)]
enum ActivationDecision {
    Request,
    Approve(Uuid),
}

impl ActivationDecision {
    fn parse(request: &str) -> Result<Self, Error> {
        if request == "new" {
            return Ok(Self::Request);
        }
        Uuid::parse_str(request)
            .map(Self::Approve)
            .map_err(|_| Error::Invalid)
    }
}

fn revision_valid(revision: &str) -> bool {
    revision.len() == 64
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

async fn stage(
    State(pool): State<PgPool>,
    Extension(chrome): Extension<Chrome>,
    Extension(actor): Extension<CheckContext>,
    Extension(authority): Extension<MutationAuthorization>,
    csrf: Option<Extension<Verified>>,
    Query(query): Query<Language>,
    form: Result<Form<Stage>, FormRejection>,
) -> Response {
    let chrome = localized(chrome, query.lang.as_deref());
    let Ok(Form(Stage {
        current,
        offer,
        new_offer,
        price,
        reason,
    })) = form
    else {
        return Error::Invalid.response(&chrome);
    };
    let new_offer = new_offer.filter(|key| !key.is_empty());
    let reason_codes: &[&str] = if new_offer.is_some() {
        &["new_offer"]
    } else {
        &["price_correction"]
    };
    let result = staff_actions::run(
        &pool,
        Guard {
            actor,
            authority: &authority,
            csrf: csrf.map(|v| v.0),
        },
        Action {
            permission: Permission::ImportStoreCatalog,
            reason: &reason,
            reason_codes,
            step_up: StepUp::SessionMfa,
        },
        || {
            if !revision_valid(&current) || !(1..=128).contains(&offer.len()) || price <= 0 {
                return Err(Error::Invalid);
            }
            Ok((vec![], (current, offer, price)))
        },
        |conn, (current, offer, price)| {
            Box::pin(async move {
                lock_current(conn, &current).await?;
                let bytes: Vec<u8> = sqlx::query_scalar(DOCUMENT)
                    .bind(&current)
                    .fetch_one(&mut *conn)
                    .await?;
                let base = parse(&bytes)?;
                if let Some(key) = new_offer {
                    return stage_offer(conn, &base, current, offer, key, price).await;
                }
                let old_price: i64 = base
                    .offers()
                    .iter()
                    .find(|item| item.offer_key == offer)
                    .and_then(|item| item.unit_price.parse().ok())
                    .ok_or(Error::Invalid)?;
                if old_price == price {
                    return Ok(None);
                }
                let proposed = base.with_price(&offer, price).map_err(|_| Error::Invalid)?;
                let inserted = sqlx::query(
                    "INSERT INTO store_price_proposals(base_revision,offer_key,unit_price)
                     VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
                )
                .bind(&current)
                .bind(&offer)
                .bind(price)
                .execute(&mut *conn)
                .await?;
                if inserted.rows_affected() == 0 {
                    return Ok(None);
                }
                Ok(Some(
                    CommerceAudit::CatalogPriceProposal {
                        target: revision_id(proposed.revision())?,
                        base: current,
                        proposal: proposed.revision().to_owned(),
                        before: old_price,
                        after: price,
                    }
                    .into(),
                ))
            })
        },
    )
    .await;
    finish(result, &chrome, "/admin/store-catalog")
}

async fn stage_offer(
    conn: &mut PgConnection,
    base: &Catalog,
    current: String,
    source: String,
    offer: String,
    price: i64,
) -> Result<Option<staff_actions::AuditChange>, Error> {
    let proposed = base
        .with_new_offer(&source, &offer, price)
        .map_err(|_| Error::Invalid)?;
    let inserted = sqlx::query(
        "INSERT INTO store_offer_proposals(base_revision,source_offer_key,offer_key,unit_price,proposal_revision)
         VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
    )
    .bind(&current)
    .bind(&source)
    .bind(&offer)
    .bind(price)
    .bind(proposed.revision())
    .execute(conn)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(None);
    }
    Ok(Some(
        CommerceAudit::CatalogOfferProposal {
            target: revision_id(proposed.revision())?,
            base: current,
            proposal: proposed.revision().to_owned(),
            source,
            offer,
            price,
        }
        .into(),
    ))
}

async fn activate(
    State(pool): State<PgPool>,
    Extension(chrome): Extension<Chrome>,
    Extension(actor): Extension<CheckContext>,
    Extension(authority): Extension<MutationAuthorization>,
    csrf: Option<Extension<Verified>>,
    Query(query): Query<Language>,
    form: Result<Form<Activate>, FormRejection>,
) -> Response {
    let chrome = localized(chrome, query.lang.as_deref());
    let Ok(Form(Activate {
        current,
        revision,
        generation,
        request,
        reason,
    })) = form
    else {
        return Error::Invalid.response(&chrome);
    };
    let result = staff_actions::run(
        &pool,
        Guard {
            actor,
            authority: &authority,
            csrf: csrf.map(|v| v.0),
        },
        Action {
            permission: Permission::ActivateStoreCatalog,
            reason: &reason,
            reason_codes: &["game_catalog_verified"],
            step_up: StepUp::SessionMfa,
        },
        || {
            if generation < 0
                || !revision_valid(&revision)
                || (!current.is_empty() && !revision_valid(&current))
            {
                return Err(Error::Invalid);
            }
            let decision = ActivationDecision::parse(&request)?;
            Ok((vec![], (current, revision, generation, decision)))
        },
        |conn, (current, revision, generation, decision)| {
            Box::pin(apply_activation(
                conn,
                actor.account,
                current,
                revision,
                generation,
                decision,
            ))
        },
    )
    .await;
    finish(result, &chrome, "/admin/store-activation")
}

async fn apply_activation(
    conn: &mut PgConnection,
    actor: Uuid,
    current: String,
    revision: String,
    generation: i64,
    decision: ActivationDecision,
) -> Result<Option<staff_actions::AuditChange>, Error> {
    // The CLI uses the same pointer lock. Read the generation after acquiring it.
    let prior = lock_current(conn, &current).await?;
    let latest: i64 = sqlx::query_scalar(GENERATION).fetch_one(&mut *conn).await?;
    if generation != latest {
        return Err(Error::Conflict);
    }
    let (bytes, imported_by): (Vec<u8>, Uuid) = sqlx::query_as(
        "SELECT canonical_bytes, imported_by FROM store_price_list_imports WHERE catalog_revision=$1",
    )
    .bind(&revision)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(Error::Invalid)?;
    if !Catalog::verified_game_import(&bytes, &revision) {
        return Err(Error::Invalid);
    }
    if imported_by == actor {
        return Err(Error::Forbidden);
    }

    if prior.as_deref() == Some(&revision) && decision == ActivationDecision::Request {
        return Ok(None);
    }
    let ActivationDecision::Approve(id) = decision else {
        let id = Uuid::now_v7();
        let inserted = sqlx::query(
            "INSERT INTO store_catalog_browser_activation_requests
             (request_id,previous_revision,catalog_revision,generation,requested_by)
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT (generation,catalog_revision) DO NOTHING",
        )
        .bind(id)
        .bind(&prior)
        .bind(&revision)
        .bind(generation)
        .bind(actor)
        .execute(&mut *conn)
        .await?;
        return Ok((inserted.rows_affected() == 1).then(|| {
            CommerceAudit::CatalogActivationRequested {
                id,
                before: prior,
                after: revision,
                generation,
            }
            .into()
        }));
    };

    // The pointer lock serializes request creation and consumption with all activations.
    let requester: Uuid = sqlx::query_scalar(
        "SELECT r.requested_by FROM store_catalog_browser_activation_requests r
         WHERE r.request_id=$1 AND r.catalog_revision=$2 AND r.generation=$3
           AND r.previous_revision IS NOT DISTINCT FROM $4
           AND NOT EXISTS (SELECT 1 FROM store_catalog_activations a WHERE a.activation_id=r.request_id)",
    )
    .bind(id)
    .bind(&revision)
    .bind(generation)
    .bind(&prior)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(Error::Conflict)?;
    if requester == actor {
        return Err(Error::Forbidden);
    }
    sqlx::query(
        "UPDATE store_active_catalog SET catalog_revision=$1,activated_by=$2,updated_at=now() WHERE id=1",
    )
    .bind(&revision)
    .bind(actor)
    .execute(&mut *conn)
    .await
    .map_err(|error| {
        if oteryn_store::catalog::native_catalog_pinned(&error) {
            Error::Conflict
        } else {
            error.into()
        }
    })?;
    sqlx::query(
        "INSERT INTO store_catalog_activations
         (previous_revision,catalog_revision,actor_id,activation_id) VALUES ($1,$2,$3,$4)",
    )
    .bind(&prior)
    .bind(&revision)
    .bind(actor)
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(Some(
        CommerceAudit::CatalogActivation {
            id,
            before: prior,
            after: revision,
            generation,
            requester,
        }
        .into(),
    ))
}

async fn lock_current(conn: &mut PgConnection, expected: &str) -> Result<Option<String>, Error> {
    let current: Option<String> = sqlx::query_scalar(
        "SELECT catalog_revision FROM store_active_catalog WHERE id=1 FOR UPDATE",
    )
    .fetch_one(conn)
    .await?;
    if current.as_deref().unwrap_or_default() != expected {
        return Err(Error::Conflict);
    }
    Ok(current)
}

fn revision_id(revision: &str) -> Result<Uuid, Error> {
    Uuid::parse_str(revision.get(..32).ok_or(Error::Unavailable)?).map_err(|_| Error::Unavailable)
}

fn finish(result: Result<(), Error>, chrome: &Chrome, route: &str) -> Response {
    match result {
        Ok(()) => Redirect::to(&format!("{route}?lang={}", chrome.lang)).into_response(),
        Err(error) => error.response(chrome),
    }
}

#[cfg(test)]
mod tests;
