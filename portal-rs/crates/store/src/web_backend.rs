//! Explicit composition seams keep browser authorization separate from internal mTLS.
use std::sync::Arc;

use oteryn_wallet::{AccountStateReader, AuditHook, Ledger, TransferBlockCheck};
use oteryn_web::session::BrowserSession;
use sqlx::{PgConnection, PgExecutor, PgPool};
use uuid::Uuid;

use super::{Error, FutureResult, Package, PurchaseForm};
use crate::{
    catalog::{Catalog, CatalogFlags, CatalogStore, Offer},
    purchase,
};

/// Implementations must resolve current account restrictions and ownership. Unknown denies.
pub trait Access: Send + Sync {
    fn active(&self, account: Uuid) -> FutureResult<'_, bool>;
    fn target<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        account: Uuid,
        character: Uuid,
        world: Uuid,
    ) -> FutureResult<'a, bool>;
    fn has_purchase_target(&self, account: Uuid) -> FutureResult<'_, bool>;
}

/// The caller binds a package to server-side pricing and conversion policy. Creation
/// must deduplicate the operation key and must never credit coins from a browser return.
pub trait TopUps: Send + Sync {
    fn test_checkout(&self) -> bool {
        false
    }
    fn checkout_status_available(&self) -> bool {
        self.test_checkout()
    }
    fn checkout(
        &self,
        _account: Uuid,
        _intent: Uuid,
        _action: Option<String>,
    ) -> FutureResult<'_, Option<super::Checkout>> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    fn packages(&self) -> Vec<Package>;
    fn create(&self, account: Uuid, operation: Uuid, package: String) -> FutureResult<'_, Uuid>;
    fn create_for_session<'a>(
        &'a self,
        account: Uuid,
        operation: Uuid,
        package: String,
        _session: Option<&'a BrowserSession>,
    ) -> FutureResult<'a, Uuid> {
        self.create(account, operation, package)
    }
}

/// Purchase adapter uses the public T29 API, preserving its transactional decisions.
pub trait Buy: Send + Sync {
    /// An exact decision is account-bound. A fresh decision requires current target access.
    fn buy<'a>(
        &'a self,
        bytes: Vec<u8>,
        access: &'a dyn Access,
        session: &'a BrowserSession,
    ) -> FutureResult<'a, Vec<u8>>;
    fn authority(&self) -> &str;
    fn allows_browser_offer(&self, _offer: &Offer) -> bool {
        true
    }
}
impl<A, B, H, C> Buy for purchase::Purchases<A, B, H, C>
where
    A: AccountStateReader + 'static,
    B: TransferBlockCheck + 'static,
    H: AuditHook + 'static,
    C: purchase::Accounts + 'static,
{
    fn buy<'a>(
        &'a self,
        bytes: Vec<u8>,
        access: &'a dyn Access,
        session: &'a BrowserSession,
    ) -> FutureResult<'a, Vec<u8>> {
        Box::pin(async move {
            self.purchase_browser(&bytes, access, Some(session))
                .await
                .map_err(Error::from)
        })
    }
    fn allows_browser_offer(&self, offer: &Offer) -> bool {
        purchase::Purchases::allows_browser_offer(self, offer)
    }
    fn authority(&self) -> &str {
        &self.settings().source_authority
    }
}

struct WalletSession<'a>(&'a BrowserSession);

impl oteryn_wallet::TransferSession for WalletSession<'_> {
    fn live_in<'a>(
        &'a self,
        tx: &'a mut PgConnection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, sqlx::Error>> + Send + 'a>>
    {
        Box::pin(self.0.live_in(tx))
    }
}

/// Object-safe boundary for HTTP tests and composition without cyclic crate dependencies.
pub trait Backend: Send + Sync {
    fn active(&self, account: Uuid) -> FutureResult<'_, bool>;
    fn catalog(&self) -> FutureResult<'_, Option<Catalog>>;
    fn can_purchase_offer(&self, _offer: &Offer) -> bool {
        true
    }
    fn has_purchase_target(&self, _account: Uuid) -> FutureResult<'_, bool> {
        Box::pin(async { Ok(false) })
    }
    fn balance(&self, account: Uuid) -> FutureResult<'_, oteryn_wallet::Balance>;
    fn maturity_balance(
        &self,
        account: Uuid,
    ) -> FutureResult<'_, oteryn_wallet::store_sinks::StoreBalance>;
    fn history(
        &self,
        account: Uuid,
        before: Option<Uuid>,
    ) -> FutureResult<'_, Vec<oteryn_wallet::HistoryEntry>>;
    fn transfer(
        &self,
        account: Uuid,
        operation: Uuid,
        recipient: Uuid,
        amount: i64,
    ) -> FutureResult<'_, Uuid>;
    fn transfer_for_session<'a>(
        &'a self,
        account: Uuid,
        operation: Uuid,
        recipient: Uuid,
        amount: i64,
        _session: &'a BrowserSession,
    ) -> FutureResult<'a, Uuid> {
        self.transfer(account, operation, recipient, amount)
    }
    fn transfer_with_proof<'a>(
        &'a self,
        _binding: &'a oteryn_wallet::op_auth::Binding<'a>,
        _session_hash: &'a [u8],
        _session: &'a BrowserSession,
    ) -> FutureResult<'a, Uuid> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    fn grant_authorization<'a>(
        &'a self,
        _pool: &'a PgPool,
        _account: Uuid,
        _form: &'a PurchaseForm,
    ) -> FutureResult<'a, Option<(i64, String)>> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    fn purchase<'a>(
        &'a self,
        account: Uuid,
        form: PurchaseForm,
        session: &'a BrowserSession,
    ) -> FutureResult<'a, ()>;
    fn test_checkout(&self) -> bool {
        false
    }
    fn checkout_status_available(&self) -> bool {
        self.test_checkout()
    }
    fn checkout(
        &self,
        _account: Uuid,
        _intent: Uuid,
        _action: Option<String>,
    ) -> FutureResult<'_, Option<super::Checkout>> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    fn packages(&self) -> Vec<Package>;
    fn top_up<'a>(
        &'a self,
        account: Uuid,
        operation: Uuid,
        package: String,
        session: &'a BrowserSession,
    ) -> FutureResult<'a, Uuid>;
}

pub struct Domain<A, B, H> {
    pub wallet: Ledger<A, B, H>,
    pub catalog: CatalogStore,
    pub access: Arc<dyn Access>,
    pub purchases: Option<Arc<dyn Buy>>,
    pub top_ups: Option<Arc<dyn TopUps>>,
}
impl<A, B, H> std::fmt::Debug for Domain<A, B, H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Domain").finish_non_exhaustive()
    }
}
impl<A, B, H> Backend for Domain<A, B, H>
where
    A: AccountStateReader + 'static,
    B: TransferBlockCheck + 'static,
    H: AuditHook + 'static,
{
    fn active(&self, account: Uuid) -> FutureResult<'_, bool> {
        self.access.active(account)
    }
    fn catalog(&self) -> FutureResult<'_, Option<Catalog>> {
        Box::pin(async { self.catalog.active().await.map_err(|_| Error::Unavailable) })
    }
    fn can_purchase_offer(&self, offer: &Offer) -> bool {
        self.purchases
            .as_ref()
            .is_some_and(|purchases| purchases.allows_browser_offer(offer))
    }
    fn has_purchase_target(&self, account: Uuid) -> FutureResult<'_, bool> {
        self.access.has_purchase_target(account)
    }
    fn balance(&self, account: Uuid) -> FutureResult<'_, oteryn_wallet::Balance> {
        Box::pin(async move { self.wallet.balance(account).await.map_err(Error::from) })
    }
    fn maturity_balance(
        &self,
        account: Uuid,
    ) -> FutureResult<'_, oteryn_wallet::store_sinks::StoreBalance> {
        Box::pin(async move {
            self.wallet
                .store_balance(account)
                .await
                .map_err(Error::from)
        })
    }
    fn history(
        &self,
        account: Uuid,
        before: Option<Uuid>,
    ) -> FutureResult<'_, Vec<oteryn_wallet::HistoryEntry>> {
        Box::pin(async move {
            self.wallet
                .history(
                    account,
                    oteryn_wallet::HistoryPage {
                        before,
                        limit: super::HISTORY_PAGE_SIZE as u16 + 1,
                    },
                )
                .await
                .map_err(Error::from)
        })
    }
    fn transfer(
        &self,
        account: Uuid,
        operation: Uuid,
        recipient: Uuid,
        amount: i64,
    ) -> FutureResult<'_, Uuid> {
        Box::pin(async move {
            self.wallet
                .browser_transfer(operation, account, recipient, amount)
                .await
                .map(|receipt| receipt.operation_id)
                .map_err(Error::from)
        })
    }
    fn transfer_for_session<'a>(
        &'a self,
        account: Uuid,
        operation: Uuid,
        recipient: Uuid,
        amount: i64,
        session: &'a BrowserSession,
    ) -> FutureResult<'a, Uuid> {
        Box::pin(async move {
            self.wallet
                .browser_transfer_for_session(
                    operation,
                    account,
                    recipient,
                    amount,
                    &WalletSession(session),
                )
                .await
                .map(|r| r.operation_id)
                .map_err(Error::from)
        })
    }
    fn transfer_with_proof<'a>(
        &'a self,
        binding: &'a oteryn_wallet::op_auth::Binding<'a>,
        session_hash: &'a [u8],
        session: &'a BrowserSession,
    ) -> FutureResult<'a, Uuid> {
        Box::pin(async move {
            self.wallet
                .authorized_browser_transfer_for_session(
                    binding,
                    session_hash,
                    Some(&WalletSession(session)),
                )
                .await
                .map(|receipt| receipt.operation_id)
                .map_err(Error::from)
        })
    }
    fn grant_authorization<'a>(
        &'a self,
        pool: &'a PgPool,
        account: Uuid,
        form: &'a PurchaseForm,
    ) -> FutureResult<'a, Option<(i64, String)>> {
        Box::pin(async move {
            let catalog = self.catalog().await?.ok_or(Error::Unavailable)?;
            let Some(offer) = catalog
                .offers()
                .iter()
                .find(|offer| offer.offer_key == form.offer)
                .filter(|offer| {
                    offer.available()
                        && offer.unit_price == form.price
                        && offer.max_quantity >= form.quantity
                        && catalog.revision() == form.revision
                })
            else {
                return Ok(None);
            };
            if !self.can_purchase_offer(offer) {
                return Err(Error::Unavailable);
            }
            if offer.allows_pending_coins() {
                return Ok(None);
            }
            let mut conn = pool.acquire().await.map_err(|_| Error::Unavailable)?;
            if !self
                .access
                .target(&mut conn, account, form.character, form.world)
                .await?
            {
                return Err(Error::Denied);
            }
            let authority = self
                .purchases
                .as_ref()
                .ok_or(Error::Unavailable)?
                .authority();
            let total = super::amount(&form.price)?
                .checked_mul(i64::from(form.quantity))
                .ok_or(Error::Invalid)?;
            let bytes = purchase_body(authority, account, form)?;
            use sha2::{Digest, Sha256};
            Ok(Some((total, hex::encode(Sha256::digest(bytes)))))
        })
    }
    fn purchase<'a>(
        &'a self,
        account: Uuid,
        form: PurchaseForm,
        session: &'a BrowserSession,
    ) -> FutureResult<'a, ()> {
        Box::pin(async move {
            let purchases = self.purchases.as_ref().ok_or(Error::Denied)?;
            let bytes = purchase_body(purchases.authority(), account, &form)?;
            let bytes = purchases.buy(bytes, self.access.as_ref(), session).await?;
            let result: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| Error::Unavailable)?;
            match result.get("result").and_then(|v| v.as_str()) {
                Some("ACCEPTED") => Ok(()),
                Some("STALE_QUOTE") => Err(Error::Conflict),
                Some(_) => Err(Error::Denied),
                None => Err(Error::Unavailable),
            }
        })
    }
    fn test_checkout(&self) -> bool {
        self.top_ups.as_ref().is_some_and(|t| t.test_checkout())
    }
    fn checkout_status_available(&self) -> bool {
        self.top_ups
            .as_ref()
            .is_some_and(|top_ups| top_ups.checkout_status_available())
    }
    fn checkout(
        &self,
        account: Uuid,
        intent: Uuid,
        action: Option<String>,
    ) -> FutureResult<'_, Option<super::Checkout>> {
        Box::pin(async move {
            self.top_ups
                .as_ref()
                .ok_or(Error::Unavailable)?
                .checkout(account, intent, action)
                .await
        })
    }
    fn packages(&self) -> Vec<Package> {
        self.top_ups
            .as_ref()
            .map_or_else(Vec::new, |p| p.packages())
    }
    fn top_up<'a>(
        &'a self,
        account: Uuid,
        operation: Uuid,
        package: String,
        session: &'a BrowserSession,
    ) -> FutureResult<'a, Uuid> {
        Box::pin(async move {
            self.top_ups
                .as_ref()
                .ok_or(Error::Invalid)?
                .create_for_session(account, operation, package, Some(session))
                .await
        })
    }
}

fn purchase_body(authority: &str, account: Uuid, form: &PurchaseForm) -> Result<Vec<u8>, Error> {
    let request = purchase::PurchaseRequest {
        contract_version: 1,
        operation: "PurchaseStoreOfferV1".into(),
        source_authority: authority.into(),
        purchase_request_id: form.operation.to_string(),
        account_id: account.to_string(),
        character_id: form.character.to_string(),
        world_id: form.world.to_string(),
        catalog_revision: form.revision.clone(),
        offer_key: form.offer.clone(),
        currency: "COINS".into(),
        unit_price: form.price.clone(),
        quantity: form.quantity,
    };
    // Struct member order matches the canonical T29 request contract.
    let bytes = serde_json::to_vec(&request).map_err(|_| Error::Invalid)?;
    purchase::PurchaseRequest::decode(&bytes).map_err(Error::from)?;
    Ok(bytes)
}

/// Current identity state and D14 restrictions are read under the ledger transaction.
#[derive(Clone)]
struct ReadAccounts {
    pool: PgPool,
    roster_authority: Option<String>,
}
impl AccountStateReader for ReadAccounts {
    async fn safe_return(
        &self,
        db: &mut sqlx::PgConnection,
        account: uuid::Uuid,
    ) -> oteryn_wallet::AccountState {
        match oteryn_wallet::safe_return_in(db, account).await {
            Ok(true) => oteryn_wallet::AccountState::Active,
            Ok(false) => oteryn_wallet::AccountState::Inactive,
            Err(_) => oteryn_wallet::AccountState::Unavailable,
        }
    }

    async fn state(
        &self,
        conn: &mut sqlx::PgConnection,
        account: Uuid,
    ) -> oteryn_wallet::AccountState {
        match oteryn_wallet::value_eligible_in(conn, account).await {
            Ok(true) => oteryn_wallet::AccountState::Active,
            _ => oteryn_wallet::AccountState::Unknown,
        }
    }
}
impl TransferBlockCheck for ReadAccounts {
    async fn permission(
        &self,
        conn: &mut sqlx::PgConnection,
        account: Uuid,
    ) -> oteryn_wallet::TransferPermission {
        match oteryn_identity::email_change::trade_allowed(conn, account).await {
            Ok(true) => oteryn_wallet::TransferPermission::Allowed,
            Ok(false) => oteryn_wallet::TransferPermission::Blocked,
            Err(_) => oteryn_wallet::TransferPermission::Unknown,
        }
    }
}
impl AuditHook for ReadAccounts {
    async fn adjustment(
        &self,
        _: &mut sqlx::PgConnection,
        _: &oteryn_wallet::AdjustmentAudit,
    ) -> bool {
        false
    }
}
impl Access for ReadAccounts {
    fn active(&self, account: Uuid) -> FutureResult<'_, bool> {
        Box::pin(active(&self.pool, account))
    }
    fn target<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        account: Uuid,
        character: Uuid,
        world: Uuid,
    ) -> FutureResult<'a, bool> {
        Box::pin(async move {
            if self.roster_authority.is_none() {
                return Ok(false);
            }
            // A roster publisher takes FOR UPDATE here before replacing a snapshot.
            // Hold the fence for the caller's transaction, then read the roster in
            // a new statement so its snapshot includes any wait for that writer.
            let feed = sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR SHARE")
                .fetch_optional(&mut *conn)
                .await
                .map_err(|_| Error::Unavailable)?;
            if feed.is_none() {
                return Ok(false);
            }
            self.roster_has_target(conn, account, Some(character), Some(world))
                .await
        })
    }

    fn has_purchase_target(&self, account: Uuid) -> FutureResult<'_, bool> {
        Box::pin(self.roster_has_target(&self.pool, account, None, None))
    }
}

impl ReadAccounts {
    async fn roster_has_target<'a>(
        &'a self,
        db: impl PgExecutor<'a>,
        account: Uuid,
        character: Option<Uuid>,
        world: Option<Uuid>,
    ) -> Result<bool, Error> {
        let Some(authority) = self.roster_authority.as_deref() else {
            return Ok(false);
        };
        roster_target(db, authority, account, character, world)
            .await
            .map_err(|_| Error::Unavailable)
    }
}

pub(crate) async fn roster_target<'a>(
    connection: impl PgExecutor<'a>,
    authority: &str,
    account: Uuid,
    character: Option<Uuid>,
    world: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT FROM account_characters c
                    JOIN account_character_snapshots s USING (account_id)
                    JOIN account_character_feed f ON f.id=1
                        AND s.projection_epoch=f.highest_epoch AND f.highest_epoch=f.watermark_epoch
                        AND s.source_authority=f.source_authority
                    WHERE c.account_id=$1 AND ($2::uuid IS NULL OR c.character_id=$2) AND ($3::uuid IS NULL OR c.world_id=$3)
                        AND c.availability='AVAILABLE' AND NOT s.invalid AND f.source_authority=$4
                        AND f.complete_through BETWEEN extract(epoch FROM statement_timestamp())-29
                                                   AND extract(epoch FROM statement_timestamp())+1
                        AND f.complete_through>=s.source_observed_at
                        AND NOT EXISTS (
                            SELECT FROM account_characters other
                            JOIN account_character_snapshots os USING (account_id)
                            WHERE other.character_id=c.character_id AND other.account_id<>c.account_id
                                AND NOT os.invalid AND os.projection_epoch=f.highest_epoch
                                AND os.source_authority=f.source_authority
                        )
                )",
            )
            .bind(account)
            .bind(character)
            .bind(world)
            .bind(authority)
    .fetch_one(connection)
    .await
}
async fn active(pool: &PgPool, account: Uuid) -> Result<bool, Error> {
    let mut tx = pool.begin().await.map_err(|_| Error::Unavailable)?;
    sqlx::query(
        "SELECT set_config('lock_timeout','1s',true),set_config('statement_timeout','2500ms',true)",
    )
    .execute(&mut *tx)
    .await
    .map_err(|_| Error::Unavailable)?;
    let allowed = oteryn_wallet::value_eligible_in(&mut tx, account)
        .await
        .map_err(|_| Error::Unavailable)?;
    tx.commit().await.map_err(|_| Error::Unavailable)?;
    Ok(allowed)
}
pub fn configured(pool: PgPool, top_ups: Option<Arc<dyn TopUps>>) -> Arc<dyn Backend> {
    configured_with_purchases(pool, top_ups, None, None)
}

pub(super) fn configured_with_purchases(
    pool: PgPool,
    top_ups: Option<Arc<dyn TopUps>>,
    roster_authority: Option<String>,
    purchases: Option<Arc<dyn Buy>>,
) -> Arc<dyn Backend> {
    let accounts = ReadAccounts {
        pool: pool.clone(),
        roster_authority,
    };
    Arc::new(Domain {
        wallet: Ledger::new(
            pool.clone(),
            oteryn_wallet::WalletFlags { enabled: true },
            accounts.clone(),
            accounts.clone(),
            accounts.clone(),
        ),
        catalog: CatalogStore::new(pool, CatalogFlags { enabled: true }),
        access: Arc::new(accounts),
        purchases,
        top_ups,
    })
}
