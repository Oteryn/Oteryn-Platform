use super::{Error, Features, valid_id};
use oteryn_gameauth::admission::{
    self, AccountState, AccountStateLookup, AdmissionAuthority, AdmissionRequest,
    AuthorizedAccount, Future, Material,
};
use oteryn_gameauth::tickets;
use sqlx::{PgConnection, PgPool};
use std::{future::Future as StdFuture, pin::Pin};
use uuid::Uuid;

/// Mandatory ticket/admission guard. Hold this transaction through ticket issuance
/// or admission commit. Suspension writers lock the same account row exclusively,
/// so a decision cannot appear between this check and the protected effect.
/// A disabled flag denies the operation; it never bypasses enforcement.
pub async fn require_game_access(
    connection: &mut PgConnection,
    account: Uuid,
    features: Features,
) -> Result<(), Error> {
    if !features.game_access {
        return Err(Error::Disabled);
    }
    valid_id(account)?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR SHARE")
            .bind(account)
            .fetch_optional(&mut *connection)
            .await?;
    if status.as_deref() != Some("active") {
        return Err(Error::Denied);
    }
    // The status read can wait for a sanction writer, so it stays its own
    // statement; this one starts after the wait and sees the committed decision.
    let (blocked, revised_ban): (bool, bool) = sqlx::query_as("SELECT EXISTS(SELECT 1 FROM sanctions WHERE account_id=$1 AND (category NOT IN ('warning','restriction','suspension') OR status NOT IN ('pending','active','expired','revoked') OR (category='suspension' AND status='active' AND effective_at <= clock_timestamp() AND (expires_at IS NULL OR expires_at > clock_timestamp())))), EXISTS(SELECT 1 FROM (SELECT DISTINCT ON (r.sanction_id) r.active,r.expires_at FROM support_sanction_revisions r JOIN support_sanction_identities i USING(sanction_id) WHERE r.account_id=$1 AND i.kind='ban' ORDER BY r.sanction_id,r.revision DESC) latest WHERE active AND (expires_at IS NULL OR expires_at > statement_timestamp()))")
        .bind(account).fetch_one(connection).await?;
    if blocked || revised_ban {
        Err(Error::Denied)
    } else {
        Ok(())
    }
}

/// Narrow seam for the ticket task: bearer/scope validation remains with that
/// authority. The callback must write the ticket using only this connection and
/// must not perform external side effects. Refusal rolls back every write.
pub async fn ticket_transaction<T, F>(
    pool: &PgPool,
    account: Uuid,
    features: Features,
    issue: F,
) -> Result<T, Error>
where
    T: Send,
    F: for<'a> FnOnce(
        &'a mut PgConnection,
    ) -> Pin<Box<dyn StdFuture<Output = Result<T, Error>> + Send + 'a>>,
{
    let mut tx = pool.begin().await?;
    require_game_access(&mut tx, account, features).await?;
    let ticket = issue(&mut tx).await?;
    tx.commit().await?;
    Ok(ticket)
}

#[derive(Debug, Clone, Copy)]
pub struct AdmissionAccounts(pub Features);
impl AccountStateLookup for AdmissionAccounts {
    fn state<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        account: Uuid,
    ) -> Future<'a, AccountState> {
        Box::pin(async move {
            match require_game_access(connection, account, self.0).await {
                Ok(()) => Ok(AccountState::Active),
                Err(Error::Denied) => Ok(AccountState::Suspended),
                Err(Error::InvalidInput) => Ok(AccountState::Unknown),
                Err(_) => Err(admission::Error::Unavailable),
            }
        })
    }
}

/// Decorate the ticket/signing authority, including idempotent replay (which T19
/// deliberately delegates to its authority). Mount this with AdmissionAccounts.
#[derive(Debug)]
pub struct GuardedAdmission<A> {
    authority: A,
    features: Features,
}
impl<A> GuardedAdmission<A> {
    pub fn new(authority: A, features: Features) -> Self {
        Self {
            authority,
            features,
        }
    }
}
fn admission_error(error: Error) -> admission::Error {
    match error {
        Error::Denied | Error::InvalidInput => admission::Error::SecurityDenied,
        _ => admission::Error::Unavailable,
    }
}
impl<A: AdmissionAuthority> AdmissionAuthority for GuardedAdmission<A> {
    fn redeem<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        request: &'a AdmissionRequest,
    ) -> Future<'a, AuthorizedAccount> {
        Box::pin(async move {
            let account = self.authority.redeem(connection, request).await?;
            require_game_access(connection, account.id, self.features)
                .await
                .map_err(admission_error)?;
            Ok(account)
        })
    }
    fn validate_replay<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        request: &'a AdmissionRequest,
        body: &'a [u8],
    ) -> Future<'a, ()> {
        Box::pin(async move {
            let account: Uuid =
                sqlx::query_scalar("SELECT account_id FROM native_admissions WHERE attempt_ref=$1")
                    .bind(request.attempt_ref)
                    .fetch_one(&mut *connection)
                    .await
                    .map_err(|_| admission::Error::ReconciliationRequired)?;
            require_game_access(connection, account, self.features)
                .await
                .map_err(admission_error)?;
            self.authority
                .validate_replay(connection, request, body)
                .await
        })
    }
    fn issue<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        request: &'a AdmissionRequest,
        account: AuthorizedAccount,
    ) -> Future<'a, Material> {
        Box::pin(async move {
            require_game_access(connection, account.id, self.features)
                .await
                .map_err(admission_error)?;
            self.authority.issue(connection, request, account).await
        })
    }
}

/// Ticket issuance and native-character reads (T17): decorate the OAuth authority
/// so a suspended, closed or unknown account is refused on the same transaction
/// connection the ticket is written on. Mount it wherever `Tickets` is composed.
#[derive(Debug)]
pub struct GuardedTickets<A> {
    authority: A,
    features: Features,
}
impl<A> GuardedTickets<A> {
    pub fn new(authority: A, features: Features) -> Self {
        Self {
            authority,
            features,
        }
    }
}
impl<A: tickets::OAuthAuthority> tickets::OAuthAuthority for GuardedTickets<A> {
    fn verify<'a>(
        &'a self,
        connection: &'a mut PgConnection,
        bearer: &'a str,
        consume: bool,
    ) -> tickets::ResultFuture<'a, tickets::Principal> {
        Box::pin(async move {
            let principal = self.authority.verify(connection, bearer, consume).await?;
            match require_game_access(connection, principal.account_id, self.features).await {
                Ok(()) => Ok(principal),
                Err(Error::Denied | Error::InvalidInput) => Err(tickets::Error::Unauthorized),
                Err(_) => Err(tickets::Error::Unavailable),
            }
        })
    }
}

/// The device surface uses the same injected wrapper and sanctions decision as
/// OAuth tickets. `use_native` runs only after device authentication, inside the
/// account-locked transaction, and refusal rolls back credential rotation too.
impl<A: oteryn_gameauth::devices::NativeAuthority> oteryn_gameauth::devices::NativeAuthority
    for GuardedTickets<A>
{
    fn deployment_ready(&self) -> Result<(), oteryn_gameauth::devices::Failure> {
        self.authority.deployment_ready()
    }
    fn enroll<'a>(
        &'a self,
        db: &'a mut PgConnection,
        bearer: &'a str,
    ) -> oteryn_gameauth::devices::NativeFuture<'a, oteryn_gameauth::devices::Enrollment> {
        self.authority.enroll(db, bearer)
    }
    fn verify<'a>(
        &'a self,
        db: &'a mut PgConnection,
        auth: &'a oteryn_gameauth::devices::Authorization,
    ) -> oteryn_gameauth::devices::NativeFuture<'a, ()> {
        self.authority.verify(db, auth)
    }
    fn use_native<'a>(
        &'a self,
        db: &'a mut PgConnection,
        auth: &'a oteryn_gameauth::devices::Authorization,
        family: Uuid,
        purpose: oteryn_gameauth::devices::Purpose,
    ) -> oteryn_gameauth::devices::NativeFuture<'a, oteryn_gameauth::devices::NativeResult> {
        Box::pin(async move {
            require_game_access(db, auth.account_id, self.features)
                .await
                .map_err(|error| match error {
                    Error::Denied | Error::InvalidInput => {
                        oteryn_gameauth::devices::Failure::Denied
                    }
                    _ => oteryn_gameauth::devices::Failure::Unavailable,
                })?;
            self.authority.use_native(db, auth, family, purpose).await
        })
    }
}

/// Composes both mandatory checks using T19's existing wire/status implementation.
/// Private ingress and service authentication remain governed by AdmissionConfig.
pub fn admission_router<A: AdmissionAuthority + 'static>(
    pool: PgPool,
    config: admission::AdmissionConfig,
    authority: A,
    features: Features,
) -> axum::Router {
    admission::router(
        pool,
        config,
        std::sync::Arc::new(AdmissionAccounts(features)),
        std::sync::Arc::new(GuardedAdmission::new(authority, features)),
    )
}
