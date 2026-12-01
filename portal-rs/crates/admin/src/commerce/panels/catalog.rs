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

#[derive(Clone, Copy)]
struct BrowserCheckoutEnabled(bool);

pub fn staging(pool: PgPool, get_config: impl Fn(&str) -> Option<String>) -> Router {
    let checkout_enabled = get_config("OTERYN_SHOP_ENABLED").as_deref() == Some("true")
        && oteryn_store::purchase::Settings::from_lookup(get_config).valid();
    Router::new()
        .route(
            "/admin/store-catalog",
            get(offers)
                .layer(Extension(BrowserCheckoutEnabled(checkout_enabled)))
                .post(stage),
        )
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
    revisions: Vec<Comparison>,
    next_revision: Option<String>,
    activation: bool,
    browser_checkout_enabled: bool,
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
    Extension(BrowserCheckoutEnabled(browser_checkout_enabled)): Extension<BrowserCheckoutEnabled>,
    Query(query): Query<Language>,
) -> Response {
    let chrome = localized(chrome, query.lang.as_deref());
    match offer_page(&pool, &session, chrome.clone(), browser_checkout_enabled).await {
        Ok(page) => render(&page),
        Err(error) => error.response(&chrome),
    }
}

async fn offer_page(
    pool: &PgPool,
    session: &BrowserSession,
    chrome: Chrome,
    browser_checkout_enabled: bool,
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
    Ok(Page {
        chrome,
        title: "commerce-catalog",
        csrf,
        current: current.unwrap_or_default(),
        generation: 0,
        offers,
        proposals,
        revisions: vec![],
        next_revision: None,
        activation: false,
        browser_checkout_enabled,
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
               SELECT i.catalog_revision,i.canonical_bytes,i.created_at,r.request_id,r.requested_by,
                      (r.request_id IS NOT NULL) AS pending
               FROM store_price_list_imports i
               LEFT JOIN store_catalog_activation_requests r
                 ON r.catalog_revision=i.catalog_revision AND r.generation=$2
                 AND r.previous_revision IS NOT DISTINCT FROM $1
           )
           SELECT catalog_revision,canonical_bytes,request_id,requested_by FROM revisions
           WHERE catalog_revision IS DISTINCT FROM $1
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
        revisions,
        next_revision,
        activation: true,
        browser_checkout_enabled: false,
    })
}

#[derive(Deserialize)]
struct Stage {
    current: String,
    offer: String,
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
        price,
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
            permission: Permission::ImportStoreCatalog,
            reason: &reason,
            reason_codes: &["price_correction"],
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
    if prior.as_deref() == Some(&revision) && decision == ActivationDecision::Request {
        return Ok(None);
    }
    let bytes: Vec<u8> = sqlx::query_scalar(DOCUMENT)
        .bind(&revision)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(Error::Invalid)?;
    if !Catalog::verified_game_import(&bytes, &revision) {
        return Err(Error::Invalid);
    }

    let ActivationDecision::Approve(id) = decision else {
        let id = Uuid::now_v7();
        let inserted = sqlx::query(
            "INSERT INTO store_catalog_activation_requests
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
        "SELECT r.requested_by FROM store_catalog_activation_requests r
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
        "INSERT INTO store_catalog_activations
         (previous_revision,catalog_revision,actor_id,activation_id) VALUES ($1,$2,$3,$4)",
    )
    .bind(&prior)
    .bind(&revision)
    .bind(actor)
    .bind(id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE store_active_catalog SET catalog_revision=$1,activated_by=$2,updated_at=now() WHERE id=1",
    )
    .bind(&revision)
    .bind(actor)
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
mod tests {
    use super::*;
    use oteryn_store::catalog::Unit;

    #[test]
    fn catalog_activation_form_requires_explicit_request_or_approval() -> Result<(), Error> {
        let id = Uuid::now_v7();
        assert_eq!(
            ActivationDecision::parse("new")?,
            ActivationDecision::Request
        );
        assert_eq!(
            ActivationDecision::parse(&id.to_string())?,
            ActivationDecision::Approve(id)
        );
        for value in ["", "approve", "bad"] {
            assert!(matches!(
                ActivationDecision::parse(value),
                Err(Error::Invalid)
            ));
        }
        Ok(())
    }

    #[test]
    fn catalog_browser_checkout_requires_enabled_checkout_and_eligible_offer()
    -> Result<(), askama::Error> {
        let mut page = Page {
            chrome: Chrome {
                lang: "en".into(),
                ..Chrome::default()
            },
            title: "commerce-catalog",
            csrf: String::new(),
            current: String::new(),
            generation: 0,
            offers: vec![Offer {
                offer_key: "premium-time".into(),
                currency: "COINS".into(),
                unit_price: "25".into(),
                max_quantity: 1,
                purchasable: true,
                units: vec![Unit {
                    product_id: "oteryn.premium_time".into(),
                    product_version: "1".into(),
                    unit_kind: "PREMIUM_TIME".into(),
                    grant_key: "premium_time".into(),
                    grant_revision: "1".into(),
                    quantity: 5,
                }],
            }],
            proposals: vec![],
            revisions: vec![],
            next_revision: None,
            activation: false,
            browser_checkout_enabled: false,
        };
        assert!(
            page.render()?
                .contains("<p>Browser Store checkout · Unavailable for purchase</p>")
        );

        page.browser_checkout_enabled = true;
        assert!(
            page.render()?
                .contains("<p>Browser Store checkout · Available for purchase</p>")
        );

        page.offers[0].purchasable = false;
        assert!(
            page.render()?
                .contains("<p>Browser Store checkout · Unavailable for purchase</p>")
        );
        Ok(())
    }
}
