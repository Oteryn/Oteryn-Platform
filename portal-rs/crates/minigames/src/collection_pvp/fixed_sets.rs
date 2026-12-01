//! Publication and durable grants for fixed-content collection offers.
use super::*;
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::post,
};
use oteryn_identity::mfa::{Mfa, SESSION_GRANT_KEY};
use oteryn_web::session::BrowserSession;
use serde_json::json;

const PUBLISH_PERMISSIONS: [&str; 2] = ["admin.access", "store.catalog.activate"];
const MAX_OFFER_BYTES: usize = 8192;
const OPERATOR_PATH: &str = "/admin/collection/fixed-sets";

impl<P: SetPayment> Service<PlatformCollection, P> {
    /// Publish a new immutable SKU for an authenticated operator. Changing the
    /// offer requires a new SKU. An exact retry never republishes a retired SKU.
    pub async fn publish_set(&self, actor: Uuid, offer: &PublishedSet) -> Result<()> {
        self.publication_enabled()?;
        let mut tx = crate::browser::begin(&self.pool).await?;
        self.authorize_publisher(&mut tx, actor).await?;
        self.publish_set_in(&mut tx, actor, offer).await?;
        tx.commit().await?;
        Ok(())
    }

    fn publication_enabled(&self) -> Result<()> {
        if self.flags.sets && self.collection.available() {
            Ok(())
        } else {
            Err(Error::Unavailable)
        }
    }

    async fn authorize_publisher(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        actor: Uuid,
    ) -> Result<()> {
        Self::active(tx, actor).await?;
        // World staff take the active pointer before the RBAC writer fence.
        // Keep that order when the T90 adapter subsequently checks visibility.
        sqlx::query("SELECT version_id FROM world_active_version WHERE singleton FOR SHARE")
            .execute(&mut **tx)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared(71010)")
            .execute(&mut **tx)
            .await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT p.permission)
             FROM account_roles r JOIN role_permissions p ON p.role_id=r.role_id
             WHERE r.account_id=$1 AND p.permission=ANY($2)",
        )
        .bind(actor)
        .bind(&PUBLISH_PERMISSIONS[..])
        .fetch_one(&mut **tx)
        .await?;
        if count == PUBLISH_PERMISSIONS.len() as i64 {
            Ok(())
        } else {
            Err(Error::Refused)
        }
    }

    async fn publish_set_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        actor: Uuid,
        offer: &PublishedSet,
    ) -> Result<()> {
        if offer.id.is_nil() || offer.version <= 0 || offer.price <= 0 {
            return Err(Error::Invalid);
        }
        validate_cards(&offer.cards)?;
        let inserted = sqlx::query(
            "INSERT INTO collection_pvp_sets(id,version,price,cards,published)
             VALUES($1,$2,$3,$4,true) ON CONFLICT(id) DO NOTHING",
        )
        .bind(offer.id)
        .bind(offer.version)
        .bind(offer.price)
        .bind(&offer.cards)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            let replay: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM collection_pvp_sets s JOIN audit_log a ON a.request_id=s.id
                    WHERE s.id=$1 AND s.version=$2 AND s.price=$3 AND s.cards=$4
                      AND a.actor=$5 AND a.action='collection.set.published' AND a.target=s.id::text
                 )",
            )
            .bind(offer.id)
            .bind(offer.version)
            .bind(offer.price)
            .bind(&offer.cards)
            .bind(actor)
            .fetch_one(&mut **tx)
            .await?;
            return if replay { Ok(()) } else { Err(Error::Refused) };
        }

        // The Platform adapter resolves and locks qualified T90 definitions.
        // Ownership writes are the purchase service's responsibility.
        self.collection.grant(tx, actor, &offer.cards).await?;
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES($1,'collection.set.published',$2,'null'::jsonb,$3,$4)",
        )
        .bind(actor)
        .bind(offer.id.to_string())
        .bind(json!({ "version": offer.version, "price": offer.price, "cards": offer.cards }))
        .bind(offer.id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

/// Write the qualified card quantities from the receipt in the purchase transaction.
pub(super) async fn store_grants(tx: &mut Transaction<'_, Postgres>, purchase: Uuid) -> Result<()> {
    sqlx::query(
        "INSERT INTO collection_pvp_set_grants(purchase_id,account_id,card_id,quantity)
         SELECT p.id,p.account_id,card.key::uuid,card.value::integer
         FROM collection_pvp_purchases p CROSS JOIN LATERAL jsonb_each_text(p.cards) card
         WHERE p.id=$1 ORDER BY card.key",
    )
    .bind(purchase)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Mount under the admin guard with `Permission::ActivateStoreCatalog` for
/// staff host and CSRF enforcement. Accepts an offer with explicit card quantities.
pub fn configured_operator_routes(
    pool: PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<Router> {
    let flags = Flags {
        sets: lookup("OTERYN_COLLECTION_SETS_ENABLED").as_deref() == Some("true"),
        pvp: false,
    };
    if !flags.sets
        || !oteryn_world::configured_world_enabled_from(lookup)
        || lookup("OTERYN_ADMIN_PANEL").as_deref() != Some("true")
    {
        return None;
    }
    let mfa = Mfa::configured_from(pool.clone(), lookup).ok()?;
    let world =
        oteryn_world::WorldStore::new(pool.clone(), oteryn_world::WorldOptions { enabled: true });
    let progress = oteryn_playerdata::progress::ProgressStore::new(
        pool.clone(),
        Default::default(),
        Vec::new(),
    );
    let catalogue = crate::collection::Collection::new(
        pool.clone(),
        world,
        progress,
        crate::collection::Flags { collection: true },
        None,
    );
    let sets = Service::new(
        pool,
        flags,
        PlatformCollection::new(catalogue, true),
        Unavailable,
    );
    Some(operator_routes(sets, mfa))
}

pub(super) fn operator_routes(sets: Service<PlatformCollection, Unavailable>, mfa: Mfa) -> Router {
    Router::new()
        .route(OPERATOR_PATH, post(publish))
        .layer(DefaultBodyLimit::max(MAX_OFFER_BYTES))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            MAX_OFFER_BYTES,
        ))
        .layer(axum::middleware::from_fn(crate::browser::deadline))
        .with_state(Operator { sets, mfa })
}

#[derive(Clone)]
struct Operator {
    sets: Service<PlatformCollection, Unavailable>,
    mfa: Mfa,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OfferInput {
    id: Uuid,
    version: i64,
    price: i64,
    cards: Vec<CardInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CardInput {
    card_id: Uuid,
    quantity: u32,
}

impl TryFrom<OfferInput> for PublishedSet {
    type Error = Error;

    fn try_from(input: OfferInput) -> Result<Self> {
        let count = input.cards.len();
        let cards: serde_json::Map<_, _> = input
            .cards
            .into_iter()
            .map(|card| (card.card_id.to_string(), Value::from(card.quantity)))
            .collect();
        if cards.len() != count {
            return Err(Error::Invalid);
        }
        Ok(Self {
            id: input.id,
            version: input.version,
            price: input.price,
            cards: Value::Object(cards),
        })
    }
}

async fn publish(
    State(operator): State<Operator>,
    Extension(session): Extension<BrowserSession>,
    Json(input): Json<OfferInput>,
) -> impl IntoResponse {
    let status = match operator.publish(&session, input).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(Error::Invalid) => StatusCode::UNPROCESSABLE_ENTITY,
        Err(Error::Refused) => StatusCode::FORBIDDEN,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    };
    ([(header::CACHE_CONTROL, "private, no-store")], status)
}

impl Operator {
    async fn publish(&self, session: &BrowserSession, input: OfferInput) -> Result<()> {
        let actor = session.account_id().await.ok_or(Error::Refused)?;
        let hash = session.identity_hash().await.ok_or(Error::Refused)?;
        let offer = PublishedSet::try_from(input)?;
        self.sets.publication_enabled()?;
        let mut tx = crate::browser::begin(&self.sets.pool).await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Match the MFA writer's account-first lock order.
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(actor)
            .execute(&mut *tx)
            .await?;
        self.sets.authorize_publisher(&mut tx, actor).await?;
        let (grant, session_expires): (String, time::OffsetDateTime) = sqlx::query_as(
            "SELECT s.data->>$3::text,least(s.idle_expires_at,s.absolute_expires_at,t.expires_at)
             FROM web_sessions s JOIN accounts a ON a.id=s.account_id
             JOIN account_mfa_totp m ON m.account_id=a.id
             JOIN account_mfa_tokens t ON t.account_id=m.account_id AND t.generation=m.generation
               AND t.purpose='grant' AND t.token_hash=sha256(convert_to(s.data->>$3::text,'UTF8'))
             WHERE s.id_hash=$1 AND s.account_id=$2
               AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()
               AND s.authorization_generation=a.native_security_generation
             FOR SHARE OF s,m,t",
        )
        .bind(hash)
        .bind(actor)
        .bind(SESSION_GRANT_KEY)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Refused)?;
        self.sets.publish_set_in(&mut tx, actor, &offer).await?;
        if !self
            .mfa
            .satisfied_in_transaction(&mut tx, actor, &grant)
            .await?
        {
            return Err(Error::Refused);
        }
        let session_live: bool = sqlx::query_scalar("SELECT $1::timestamptz>clock_timestamp()")
            .bind(session_expires)
            .fetch_one(&mut *tx)
            .await?;
        if !session_live {
            return Err(Error::Refused);
        }
        tx.commit().await?;
        Ok(())
    }
}
