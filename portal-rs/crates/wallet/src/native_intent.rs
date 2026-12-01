//! Platform issuance and one-use authorization for private Game v2 mutations.
use crate::{Error, Refusal, ledger, op_auth};
use axum::{
    Router,
    extract::Request,
    http::{StatusCode, header},
    response::Response,
    routing::post,
};
use oteryn_internal_api::{
    canonical::{self, Value},
    coins_v2::{self as v2, object, text},
    guard::{self, IdentityMap, JsonRule, PublisherKey, RoutePolicy},
};
use sqlx::{Acquire, PgConnection, PgPool, Postgres, Transaction};
use std::{future::Future, sync::Arc};
use uuid::Uuid;

pub const COIN_PATH: &str = "/internal/v2/coins/intents";
pub const STORE_ROUTE: &str = "store/purchases";

pub fn enabled() -> bool {
    std::env::var("OTERYN_COINS_V2_WIRE").as_deref() == Ok("true")
}

/// Fence issuance and the first effect across the private coin and Store routes.
pub async fn lock_operation_in(db: &mut PgConnection, operation: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 431))")
        .bind(operation)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct Session {
    pub account: Uuid,
    pub family: Uuid,
}

/// The composition root supplies Platform OAuth and the enrolled MFA verifier.
pub trait Authenticator: Clone + Send + Sync + 'static {
    fn session(&self, bearer: &str) -> impl Future<Output = Option<Session>> + Send;
    fn verify_totp(
        &self,
        db: &mut PgConnection,
        actor: Uuid,
        code: &str,
    ) -> impl Future<Output = Result<bool, sqlx::Error>> + Send;
}

pub struct IssueRequest {
    pub publisher: PublisherKey,
    pub session: Session,
    pub value: Value,
    pub buyer: Option<Uuid>,
    pub confirmation: Option<String>,
}

impl std::fmt::Debug for IssueRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssueRequest")
            .finish_non_exhaustive()
    }
}

pub fn issuer<A, F, Fut>(
    path: &'static str,
    group: &'static str,
    enabled: bool,
    identities: IdentityMap,
    auth: A,
    issue: F,
) -> Router
where
    A: Authenticator,
    F: Fn(A, IssueRequest) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send,
{
    let app = Router::new().route(
        path,
        post(move |req: Request| async move {
            if req.uri().query().is_some() {
                return v2::invalid();
            }
            let headers = req.headers();
            let bearer = headers
                .get(header::AUTHORIZATION)
                .and_then(|h| h.to_str().ok())
                .and_then(|h| h.strip_prefix("Bearer "));
            let Some(bearer) =
                bearer.filter(|_| headers.get_all(header::AUTHORIZATION).iter().count() == 1)
            else {
                return guard::failure(StatusCode::UNAUTHORIZED);
            };
            let Some(session) = auth.session(bearer).await else {
                return guard::failure(StatusCode::UNAUTHORIZED);
            };
            let mut extensions = req.into_parts().0.extensions;
            let Some(publisher) = extensions.remove::<PublisherKey>() else {
                return guard::failure(StatusCode::UNAUTHORIZED);
            };
            let Some(Value::Object(mut envelope)) = extensions.remove::<Value>() else {
                return v2::invalid();
            };
            let mut take = |key: &str| {
                envelope
                    .iter()
                    .position(|(name, _)| name == key)
                    .map(|i| envelope.remove(i).1)
            };
            let Some(value @ Value::Object(_)) = take("request") else {
                return v2::invalid();
            };
            let buyer = match take("buyer_account_id") {
                None => None,
                Some(Value::String(id)) => match ledger::wire_id(&id, false) {
                    Ok(id) => Some(id),
                    Err(_) => return v2::invalid(),
                },
                _ => return v2::invalid(),
            };
            let confirmation = match take("confirmation") {
                None => None,
                Some(Value::String(code)) if code.len() <= 36 => Some(code),
                _ => return v2::invalid(),
            };
            if !envelope.is_empty() {
                return v2::invalid();
            }
            issue(
                auth,
                IssueRequest {
                    publisher,
                    session,
                    value,
                    buyer,
                    confirmation,
                },
            )
            .await
        }),
    );
    guard::protect(
        app,
        Arc::new(identities),
        RoutePolicy {
            enabled,
            group: group.into(),
            max_body_bytes: 1536,
            max_json_depth: 4,
            json: JsonRule::Object,
        },
    )
}

/// A Game gift is a transfer on the coin wire.
pub fn coin_issuer(
    pool: PgPool,
    enabled: bool,
    identities: IdentityMap,
    auth: impl Authenticator,
) -> Router {
    v2::unavailable_adapter(issuer(
        COIN_PATH,
        v2::GROUP,
        enabled,
        identities,
        auth,
        move |auth, request| {
            let pool = pool.clone();
            async move {
                match issue_coin(&pool, auth, request).await {
                    Ok(response) => response,
                    Err(error) => ledger::wire_error(error),
                }
            }
        },
    ))
}

async fn issue_coin(
    pool: &PgPool,
    auth: impl Authenticator,
    request: IssueRequest,
) -> Result<Response, Error> {
    let Value::Object(members) = &request.value else {
        return Err(Refusal::InvalidIdentifier.into());
    };
    let keys: Vec<_> = members.iter().map(|(name, _)| name.as_str()).collect();
    let id = |name, key| ledger::wire_id(ledger::wire_member(&request.value, name)?, key);
    let (route, path, account, recipient) = match keys.as_slice() {
        [
            "operation_id",
            "sender_account_id",
            "recipient_account_id",
            "amount",
        ] if request.buyer.is_none() => {
            let sender = id("sender_account_id", false)?;
            let recipient = id("recipient_account_id", false)?;
            if sender == recipient {
                return Err(Refusal::SameAccount.into());
            }
            (
                "transfers",
                "/internal/v2/coins/transfers",
                sender,
                recipient,
            )
        }
        ["operation_id", "seller_account_id", "amount", "gold_price"] => {
            ledger::wire_amount(&request.value, "gold_price")?;
            let seller = id("seller_account_id", false)?;
            (
                "market/offers",
                "/internal/v2/coins/market/offers",
                seller,
                request.buyer.unwrap_or(seller),
            )
        }
        _ => return Err(Refusal::InvalidIdentifier.into()),
    };
    let scope = Scope {
        route,
        operation: id("operation_id", true)?,
        account,
        recipient,
        amount: ledger::wire_amount(&request.value, "amount")?,
    };
    request.issue(pool, auth, scope, path).await
}

#[derive(Debug)]
pub struct Scope {
    pub route: &'static str,
    pub operation: Uuid,
    pub account: Uuid,
    pub recipient: Uuid,
    pub amount: i64,
}

impl IssueRequest {
    pub async fn issue(
        self,
        pool: &PgPool,
        auth: impl Authenticator,
        scope: Scope,
        path: &str,
    ) -> Result<Response, Error> {
        if self.session.account != scope.account || self.buyer == Some(scope.account) {
            return Err(Refusal::AccountDenied.into());
        }
        let mut tx = pool.begin().await?;
        lock_operation_in(&mut tx, scope.operation).await?;
        crate::market_inventory::check_issuance(
            &mut tx,
            scope.operation,
            scope.route,
            self.publisher.as_bytes(),
        )
        .await?;
        if !crate::value_eligible_in(&mut tx, scope.account).await? {
            return Err(Refusal::AccountDenied.into());
        }
        // Serialize against outgoing effects without creating a Wallet for an unfunded actor.
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
            .bind(scope.account)
            .fetch_optional(&mut *tx)
            .await?;
        let (generation, totp): (i64, bool) = sqlx::query_as(
            "SELECT a.native_security_generation,
                    EXISTS(SELECT FROM account_mfa_totp WHERE account_id=a.id AND confirmed)
             FROM accounts a JOIN oauth_token_families f ON f.account_id=a.id
             WHERE a.id=$1 AND f.id=$2 AND f.scope='game:account-services'
               AND f.revoked_at IS NULL AND f.expires_at>clock_timestamp()
               AND f.native_generation=a.native_security_generation
               AND f.game_generation=a.game_auth_generation FOR SHARE OF f",
        )
        .bind(scope.account)
        .bind(self.session.family)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Refusal::AccountDenied)?;
        let within_budget = sqlx::query(
            "INSERT INTO wallet_native_intent_limits AS limits (account_id,window_at,attempts)
             VALUES ($1,clock_timestamp(),1)
             ON CONFLICT (account_id) DO UPDATE SET
               window_at=CASE WHEN limits.window_at<=clock_timestamp()-interval '1 minute'
                              THEN clock_timestamp() ELSE limits.window_at END,
               attempts=CASE WHEN limits.window_at<=clock_timestamp()-interval '1 minute'
                             THEN 1 ELSE limits.attempts+1 END
             WHERE limits.attempts<30 OR limits.window_at<=clock_timestamp()-interval '1 minute'",
        )
        .bind(scope.account)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !within_budget {
            return Ok(v2::result(StatusCode::TOO_MANY_REQUESTS, "rate_limited"));
        }
        let existing: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT intent_id, session_id FROM wallet_coin_wire_intents
             WHERE operation_id=$1 AND native_factor IS NOT NULL",
        )
        .bind(scope.operation)
        .fetch_optional(&mut *tx)
        .await?;
        let (intent, original_session) =
            existing.unwrap_or_else(|| (Uuid::now_v7(), self.session.family));
        let Value::Object(members) = self.value else {
            return Err(Refusal::InvalidIdentifier.into());
        };
        let request_with_proof = |intent, session| {
            let mut fields = members.clone();
            fields.push(("intent_id".into(), text(intent)));
            fields.push(("session_id".into(), text(session)));
            let value = Value::Object(fields);
            let bytes = canonical::encode(&value).map_err(|_| Refusal::InvalidIdentifier)?;
            Ok::<_, Error>((value, bytes))
        };
        let (mut value, bytes) = request_with_proof(intent, original_session)?;
        let binding = op_auth::Binding {
            operation: scope.operation,
            effect: op_auth::Effect::BrowserTransfer,
            sender: scope.account,
            recipient: scope.recipient,
            amount: scope.amount,
            context: "",
        };
        if existing.is_none() {
            // The mutation evaluates recovery with the actual funding policy and balance.
            let factor = confirmation_factor(&mut tx, &binding, totp).await?;
            let email = confirmation_token(&mut tx, factor).await?;
            let inserted = sqlx::query(
                "INSERT INTO wallet_coin_wire_intents
                 (operation_id,intent_id,route,publisher,account_id,security_generation,
                  session_id,request_digest,expires_at,settlement_buyer_id,native_factor,
                  confirmation_digest,confirmed_at)
                 SELECT $1,$2,$3,$4,$5,$6,$7,sha256($8),clock_timestamp()+interval '10 minutes',
                        $9,$10,sha256(convert_to($11::uuid::text,'UTF8')),
                        CASE WHEN $10='none' THEN clock_timestamp() END
                 WHERE NOT EXISTS(SELECT FROM wallet_operations WHERE id=$1)
                 ON CONFLICT (operation_id) DO NOTHING",
            )
            .bind(scope.operation)
            .bind(intent)
            .bind(scope.route)
            .bind(self.publisher.as_bytes())
            .bind(scope.account)
            .bind(generation)
            .bind(self.session.family)
            .bind(&bytes)
            .bind(self.buyer)
            .bind(factor)
            .bind(email)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() != 1 {
                return Err(Refusal::IdempotencyConflict.into());
            }
            if let Some(code) = email {
                op_auth::enqueue_confirmation(&mut tx, &binding, code).await?;
            }
        }
        let (mut factor, mut ready, live): (String, bool, bool) = sqlx::query_as(
            "SELECT native_factor, confirmed_at IS NOT NULL,
                    session_id=$9 AND (consumed_at IS NOT NULL OR
                        (expires_at>clock_timestamp() AND security_generation=$10))
             FROM wallet_coin_wire_intents
             WHERE operation_id=$1 AND intent_id=$2 AND route=$3 AND publisher=$4 AND account_id=$5
               AND session_id=$6 AND request_digest=sha256($7)
               AND settlement_buyer_id IS NOT DISTINCT FROM $8 AND native_factor IS NOT NULL
             FOR UPDATE",
        )
        .bind(scope.operation)
        .bind(intent)
        .bind(scope.route)
        .bind(self.publisher.as_bytes())
        .bind(scope.account)
        .bind(original_session)
        .bind(&bytes)
        .bind(self.buyer)
        .bind(self.session.family)
        .bind(generation)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Refusal::IdempotencyConflict)?;
        if !live {
            // Reconstruct the original signed bytes above before allowing the
            // same operation to rotate to a different authorization session.
            let renewable: bool = sqlx::query_scalar(
                "SELECT consumed_at IS NULL AND security_generation=$2
                    AND NOT EXISTS (SELECT FROM wallet_operations w WHERE w.id=i.operation_id)
                    AND route IN ('transfers','market/offers')
                    AND (maturity_eligible_at IS NOT NULL OR recovery_retry_at IS NOT NULL)
                    AND (CASE WHEN session_id=$3 THEN expires_at<=clock_timestamp()
                              ELSE NOT EXISTS (
                                SELECT FROM oauth_token_families f JOIN accounts a ON a.id=f.account_id
                                WHERE f.id=i.session_id AND a.id=i.account_id
                                  AND f.revoked_at IS NULL AND f.expires_at>clock_timestamp()
                                  AND f.native_generation=a.native_security_generation
                                  AND f.game_generation=a.game_auth_generation
                              ) END)
                 FROM wallet_coin_wire_intents i WHERE operation_id=$1",
            )
            .bind(scope.operation)
            .bind(generation)
            .bind(self.session.family)
            .fetch_one(&mut *tx)
            .await?;
            if !renewable {
                return Err(if original_session == self.session.family {
                    Refusal::AuditDenied
                } else {
                    Refusal::IdempotencyConflict
                }
                .into());
            }
            let renewed_intent = Uuid::now_v7();
            let (renewed_value, renewed_bytes) =
                request_with_proof(renewed_intent, self.session.family)?;
            factor = confirmation_factor(&mut tx, &binding, totp).await?.into();
            let email = confirmation_token(&mut tx, &factor).await?;
            ready = sqlx::query_scalar(
                "UPDATE wallet_coin_wire_intents
                 SET intent_id=$2,request_digest=sha256($3),expires_at=clock_timestamp()+interval '10 minutes',
                     session_id=$4,native_factor=$5,
                     confirmation_digest=sha256(convert_to($6::uuid::text,'UTF8')),
                     confirmed_at=CASE WHEN $5='none' THEN clock_timestamp() END
                 WHERE operation_id=$1 RETURNING confirmed_at IS NOT NULL",
            )
            .bind(scope.operation)
            .bind(renewed_intent)
            .bind(renewed_bytes)
            .bind(self.session.family)
            .bind(&factor)
            .bind(email)
            .fetch_one(&mut *tx)
            .await?;
            if let Some(code) = email {
                op_auth::enqueue_confirmation(&mut tx, &binding, code).await?;
            }
            value = renewed_value;
        }
        if !ready && let Some(code) = self.confirmation {
            let email = if factor == "email" {
                Uuid::parse_str(&code).ok()
            } else {
                None
            };
            let mut confirmation = tx.begin().await?;
            let totp_ok = factor == "totp"
                && auth
                    .verify_totp(&mut confirmation, scope.account, &code)
                    .await?;
            ready = sqlx::query(
                "UPDATE wallet_coin_wire_intents SET confirmed_at=clock_timestamp(), confirmation_digest=NULL
                 WHERE operation_id=$1 AND expires_at>clock_timestamp() AND confirmed_at IS NULL
                   AND ($2 OR confirmation_digest=sha256(convert_to($3::uuid::text,'UTF8')))",
            )
            .bind(scope.operation)
            .bind(totp_ok)
            .bind(email)
            .execute(&mut *confirmation)
            .await?
            .rows_affected() == 1;
            if ready {
                confirmation.commit().await?;
            } else {
                confirmation.rollback().await?;
            }
        }
        tx.commit().await?;
        if ready {
            Ok(v2::response(
                StatusCode::OK,
                &object([
                    ("result", text("ok")),
                    ("path", text(path)),
                    ("request", value),
                ]),
                false,
            ))
        } else {
            Ok(v2::response(
                StatusCode::CONFLICT,
                &object([
                    ("result", text("outgoing_confirmation_required")),
                    ("factor", text(factor)),
                ]),
                false,
            ))
        }
    }
}

async fn confirmation_factor(
    db: &mut PgConnection,
    binding: &op_auth::Binding<'_>,
    totp: bool,
) -> Result<&'static str, Error> {
    Ok(match (binding.needs_step_up(db).await?, totp) {
        (false, _) => "none",
        (true, true) => "totp",
        (true, false) => "email",
    })
}

async fn confirmation_token(db: &mut PgConnection, factor: &str) -> Result<Option<Uuid>, Error> {
    if factor != "email" {
        return Ok(None);
    }
    Ok(Some(
        sqlx::query_scalar("SELECT gen_random_uuid()")
            .fetch_one(db)
            .await?,
    ))
}

/// The same exact publisher, request, actor and operation are required for
/// both an initial effect and a receipt lookup by replay.
pub struct Proof<'a> {
    pub operation: Uuid,
    pub account: Uuid,
    pub route: &'a str,
    pub publisher: &'a [u8],
    pub bytes: &'a [u8],
    pub intent: Uuid,
    pub session: Uuid,
}

impl std::fmt::Debug for Proof<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Proof")
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}

impl Proof<'_> {
    pub async fn check(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        replay: bool,
    ) -> Result<bool, Error> {
        self.apply(tx, if replay { "replay" } else { "check" }, None, false)
            .await
    }

    pub async fn consume(&self, tx: &mut Transaction<'_, Postgres>) -> Result<bool, Error> {
        self.apply(tx, "consume", None, false).await
    }

    pub(crate) async fn retain_maturity(
        &self,
        db: &mut PgConnection,
        refusal: (i64, time::OffsetDateTime),
    ) -> Result<bool, Error> {
        self.apply(db, "maturity", Some(refusal), false).await
    }

    /// The mutation already verified the live proof under the operation lock.
    /// The wallet transaction rolled back, so repeat binding and session checks
    /// before retaining the refusal. Time spent rolling back must not lose it.
    pub(crate) async fn retain_timed(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        refusal: (i64, time::OffsetDateTime),
        recovery: bool,
    ) -> Result<bool, Error> {
        lock_operation_in(tx, self.operation).await?;
        if !crate::value_eligible_in(tx, self.account).await? {
            return Ok(false);
        }
        if !recovery {
            return self.apply(tx, "maturity", Some(refusal), true).await;
        }
        if !self.apply(tx, "check", None, true).await? {
            return Ok(false);
        }
        Ok(sqlx::query(
            "UPDATE wallet_coin_wire_intents
             SET recovery_retry_at=COALESCE(recovery_retry_at,$2)
             WHERE operation_id=$1",
        )
        .bind(self.operation)
        .bind(refusal.1)
        .execute(&mut **tx)
        .await?
        .rows_affected()
            == 1)
    }

    async fn apply(
        &self,
        db: &mut PgConnection,
        action: &str,
        refusal: Option<(i64, time::OffsetDateTime)>,
        checked_before_rollback: bool,
    ) -> Result<bool, Error> {
        let (transferable, eligible_at) = refusal.unzip();
        Ok(sqlx::query_scalar(
            "WITH proof AS (
                 SELECT i.operation_id FROM wallet_coin_wire_intents i JOIN accounts a ON a.id=i.account_id
                 WHERE i.operation_id=$1 AND i.account_id=$2 AND i.route=$3 AND i.publisher=$4
                   AND i.request_digest=sha256($5) AND i.intent_id=$6 AND i.session_id=$7
                   AND (i.native_factor IS NULL OR i.confirmed_at IS NOT NULL)
                   AND (($10='replay' AND i.consumed_at IS NOT NULL)
                     OR ($10<>'replay' AND i.consumed_at IS NULL AND ($11 OR i.expires_at>clock_timestamp())
                       AND i.security_generation=a.native_security_generation))
                   AND (NOT $11 OR NOT EXISTS(SELECT FROM wallet_operations o WHERE o.id=$1))
                   AND EXISTS(
                     SELECT FROM oauth_token_families f
                     WHERE f.id=$7 AND f.account_id=a.id AND f.revoked_at IS NULL
                       AND ($11 OR f.expires_at>clock_timestamp())
                       AND f.native_generation=a.native_security_generation
                       AND f.game_generation=a.game_auth_generation
                       AND (i.native_factor IS NULL OR f.scope='game:account-services')
                     FOR SHARE)
             ), applied AS (
                 UPDATE wallet_coin_wire_intents i
                 SET consumed_at=CASE WHEN $10='consume' THEN clock_timestamp() ELSE i.consumed_at END,
                     maturity_transferable=COALESCE(i.maturity_transferable,$8),
                     maturity_eligible_at=COALESCE(i.maturity_eligible_at,$9)
                 FROM proof WHERE i.operation_id=proof.operation_id AND i.consumed_at IS NULL
                   AND ($11 OR i.expires_at>clock_timestamp()) AND $10 IN ('consume','maturity')
                 RETURNING i.operation_id
             )
             SELECT CASE WHEN $10 IN ('consume','maturity') THEN EXISTS(SELECT FROM applied)
                         ELSE EXISTS(SELECT FROM proof) END",
        )
        .bind(self.operation)
        .bind(self.account)
        .bind(self.route)
        .bind(self.publisher)
        .bind(self.bytes)
        .bind(self.intent)
        .bind(self.session)
        .bind(transferable)
        .bind(eligible_at)
        .bind(action)
        .bind(checked_before_rollback)
        .fetch_one(db)
        .await?)
    }
}
