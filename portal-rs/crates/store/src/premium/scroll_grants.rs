//! `POST /internal/v1/products-entitlements/premium-scroll-grants`: the Platform's
//! final decision about the days of one Premium scroll used in the game. The contract
//! is the game's `OTERYN_GAME_PREMIUM_SCROLL_GRANT_V1`; its fixtures are in
//! `docs/contracts/fixtures/premium-scroll-grant-v1/`.
//!
//! The first decision of a receipt is stored with its grant in one transaction and
//! never changes. Anything not decided is never a `200`, so the game asks again.
//! Mount only behind the verified TLS 1.3 / HTTP/1.1 internal listener.
use super::{
    AccountState, Accounts, Error,
    http::{Rate, budget, contract_response},
    repository::Ledger,
};
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    middleware,
    response::Response,
    routing::post,
};
use http::{HeaderValue, StatusCode, header};
use oteryn_internal_api::{
    canonical::{self, Value},
    guard::{self, IdentityMap, JsonRule, RoutePolicy},
};
use sqlx::PgPool;
use std::{pin::Pin, sync::Arc};
use uuid::Uuid;

pub const PATH: &str = "/internal/v1/products-entitlements/premium-scroll-grants";
pub const GROUP: &str = "products-entitlements-premium-scroll-grants";
pub const FLAG: &str = "OTERYN_PREMIUM_SCROLL_GRANTS_ENABLED";
pub const IDENTITY: &str = "OTERYN_PREMIUM_SCROLL_GRANTS_IDENTITY";
/// The days of one scroll.
const DAYS: u16 = 30;
/// More whole days left than this refuse a scroll. The game counts the same way.
pub(super) const DAYS_LEFT_MAX: i64 = 365;

/// Whether the route answers. The caller also requires valid internal identities.
pub fn enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    [FLAG, "OTERYN_PREMIUM_ENABLED"]
        .iter()
        .all(|key| lookup(key).as_deref() == Some("true"))
}

/// Only an account that may take value now gets days, as for season pass rewards.
#[derive(Debug, Clone, Copy)]
struct EligibleAccounts;
impl Accounts for EligibleAccounts {
    fn state<'a>(
        &'a self,
        account: Uuid,
        connection: &'a mut sqlx::PgConnection,
    ) -> Pin<Box<dyn Future<Output = Result<AccountState, Error>> + Send + 'a>> {
        Box::pin(async move {
            Ok(
                if oteryn_wallet::value_eligible_in(connection, account).await? {
                    AccountState::Known
                } else {
                    AccountState::Unknown
                },
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct Grant {
    receipt_id: Uuid,
    account_id: Uuid,
    character_id: Uuid,
    world_id: Uuid,
    item_instance_id: Uuid,
    /// Any number, so a known receipt with other days is a conflict and not bad input.
    days: i32,
}
impl Grant {
    fn decode(value: &Value) -> Result<Self, Error> {
        let Value::Object(members) = value else {
            return Err(Error::Invalid);
        };
        if members.len() != 7
            || !matches!(value.get("schema"), Some(Value::String(schema))
                if schema == "oteryn.premium_scroll_grant_request.v1")
        {
            return Err(Error::Invalid);
        }
        let id = |key: &str| match value.get(key) {
            Some(Value::String(text)) => Uuid::parse_str(text)
                .ok()
                .filter(|id| id.to_string() == *text && !id.is_nil())
                .ok_or(Error::Invalid),
            _ => Err(Error::Invalid),
        };
        let v7 = |key: &str| {
            id(key).and_then(|id| {
                if id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122 {
                    Ok(id)
                } else {
                    Err(Error::Invalid)
                }
            })
        };
        let days = match value.get("days") {
            Some(Value::Unsigned(days)) => i32::try_from(*days).ok(),
            Some(Value::Signed(days)) => i32::try_from(*days).ok(),
            _ => None,
        };
        Ok(Self {
            receipt_id: v7("receipt_id")?,
            account_id: v7("account_id")?,
            character_id: id("character_id")?,
            world_id: id("world_id")?,
            item_instance_id: id("item_instance_id")?,
            days: days.ok_or(Error::Invalid)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Granted,
    LimitReached,
    AccountNotEligible,
}
impl Decision {
    fn stored(result: &str, reason: Option<&str>) -> Result<Self, Error> {
        match (result, reason) {
            ("GRANTED", None) => Ok(Self::Granted),
            ("REFUSED", Some("LIMIT_REACHED")) => Ok(Self::LimitReached),
            ("REFUSED", Some("ACCOUNT_NOT_ELIGIBLE")) => Ok(Self::AccountNotEligible),
            _ => Err(Error::Unavailable),
        }
    }
    fn result(self) -> &'static str {
        match self {
            Self::Granted => "GRANTED",
            Self::LimitReached | Self::AccountNotEligible => "REFUSED",
        }
    }
    fn reason(self) -> Option<&'static str> {
        match self {
            Self::Granted => None,
            Self::LimitReached => Some("LIMIT_REACHED"),
            Self::AccountNotEligible => Some("ACCOUNT_NOT_ELIGIBLE"),
        }
    }
    fn encode(self, receipt: Uuid) -> Result<Vec<u8>, Error> {
        let text = |value: &str| Value::String(value.to_owned());
        canonical::encode(&Value::Object(vec![
            (
                "schema".into(),
                text("oteryn.premium_scroll_grant_answer.v1"),
            ),
            ("receipt_id".into(), Value::String(receipt.to_string())),
            ("result".into(), text(self.result())),
            ("reason".into(), self.reason().map_or(Value::Null, text)),
        ]))
        .map_err(|_| Error::Unavailable)
    }
}

#[derive(Debug, sqlx::FromRow)]
struct Stored {
    #[sqlx(flatten)]
    grant: Grant,
    result: String,
    reason: Option<String>,
}

/// The stored decision of this receipt, or a new one. A lost answer or commit is safe:
/// the game repeats the request and reads what was stored.
async fn decide(pool: &PgPool, ledger: &Ledger, grant: &Grant) -> Result<Decision, Error> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    // Only this route takes this lock, before any account row.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 30))")
        .bind(grant.receipt_id.to_string())
        .execute(&mut *tx)
        .await?;
    let stored: Option<Stored> = sqlx::query_as(
        "SELECT receipt_id,account_id,character_id,world_id,item_instance_id,days,result,reason
           FROM premium_scroll_grants WHERE receipt_id=$1",
    )
    .bind(grant.receipt_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(stored) = stored {
        if stored.grant != *grant {
            return Err(Error::Conflict);
        }
        return Decision::stored(&stored.result, stored.reason.as_deref());
    }
    if grant.days != i32::from(DAYS) {
        return Err(Error::Invalid);
    }
    let decision = match ledger
        .grant_scroll_in(&mut tx, grant.account_id, grant.receipt_id, DAYS)
        .await
    {
        Ok(()) => Decision::Granted,
        // Both refusals come before the first ledger write.
        Err(Error::Horizon) => Decision::LimitReached,
        Err(Error::UnknownAccount) => Decision::AccountNotEligible,
        Err(error) => return Err(error),
    };
    sqlx::query(
        "INSERT INTO premium_scroll_grants
           (receipt_id,account_id,character_id,world_id,item_instance_id,days,result,reason,
            ledger_request_id)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,CASE WHEN $7::text='GRANTED' THEN $1::uuid END)",
    )
    .bind(grant.receipt_id)
    .bind(grant.account_id)
    .bind(grant.character_id)
    .bind(grant.world_id)
    .bind(grant.item_instance_id)
    .bind(grant.days)
    .bind(decision.result())
    .bind(decision.reason())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(decision)
}

#[derive(Debug)]
struct Shared {
    pool: PgPool,
    ledger: Ledger,
}

/// `identities` is the complete process map, so this peer is part of the one overlap
/// check with every other internal purpose.
pub fn router(pool: PgPool, enabled: bool, identities: Arc<IdentityMap>) -> Router {
    let policy = RoutePolicy {
        enabled,
        group: GROUP.into(),
        max_body_bytes: 1024,
        max_json_depth: 4,
        json: JsonRule::Object,
    };
    let shared = Arc::new(Shared {
        ledger: Ledger::new(pool.clone(), Arc::new(EligibleAccounts), enabled),
        pool,
    });
    let routes = Router::new().route(PATH, post(grant)).with_state(shared);
    let routes = guard::validate_body(routes, policy.clone()).route_layer(
        middleware::from_fn_with_state(Arc::new(Rate::default()), budget),
    );
    guard::protect_peer(routes, identities, policy).layer(middleware::from_fn(contract_response))
}

async fn grant(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let grant = request
        .extensions()
        .get::<Value>()
        .ok_or(Error::Invalid)
        .and_then(Grant::decode);
    let answer = async {
        let grant = grant?;
        decide(&shared.pool, &shared.ledger, &grant)
            .await?
            .encode(grant.receipt_id)
    };
    match answer.await {
        Ok(bytes) => {
            let mut response = Response::new(Body::from(bytes));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
        }
        Err(Error::Invalid) => guard::failure(StatusCode::BAD_REQUEST),
        Err(Error::Conflict) => guard::failure(StatusCode::CONFLICT),
        Err(_) => guard::failure(StatusCode::SERVICE_UNAVAILABLE),
    }
}

#[cfg(test)]
mod tests;
