//! Adapts account-scoped generic rights to the accepted Profile-B authority wire.
//! B2 uses the shared publication journal, where generic and Premium hints
//! already receive durable positions in their lifecycle transactions.

use std::sync::Arc;

use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    entitlement_config::EntitlementLedgerFlags,
    entitlement_read::{EntitlementRead, MAX_PAGE_SIZE},
    premium::{
        Error,
        profile_b::{Entitlements, LEASE_POLICY, NoGenericLedger, Product, Read, Record},
    },
};

#[derive(Debug)]
struct GenericLedger(EntitlementRead);

/// Preserve the original authority source unless the generic ledger is opted in.
pub fn authority_source(flags: EntitlementLedgerFlags) -> Arc<dyn Entitlements> {
    if flags.enabled() {
        Arc::new(GenericLedger(EntitlementRead::new(flags)))
    } else {
        Arc::new(NoGenericLedger)
    }
}

impl Entitlements for GenericLedger {
    fn read<'a>(
        &'a self,
        account: Uuid,
        product: &'a Product,
        connection: &'a mut PgConnection,
    ) -> Read<'a> {
        Box::pin(async move {
            // A configured but undeclared product cannot issue negative evidence.
            let eligible: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM profile_b_generic_products
                 WHERE product_id = $1 AND product_version = $2::bigint)",
            )
            .bind(&product.id)
            .bind(product.version)
            .fetch_one(&mut *connection)
            .await?;
            if !eligible {
                return Err(Error::Unavailable);
            }

            // Authority holds the account fence. ENT-1 guarantees one right
            // per account and eligible product/version.
            // The ledger version domain is integral, but numeric text can retain scale.
            let version = product.version.to_string();
            let mut offset = 0;
            loop {
                let page = self
                    .0
                    .current_rights(connection, account, offset, MAX_PAGE_SIZE)
                    .await
                    .map_err(|_| Error::Unavailable)?;
                let last_page = page.len() < MAX_PAGE_SIZE as usize;
                if let Some(right) = page.into_iter().find(|right| {
                    right.snapshot.product_id == product.id
                        && right.snapshot.product_version.split('.').next()
                            == Some(version.as_str())
                }) {
                    let snapshot = right.snapshot;
                    let revoked = match snapshot.state.as_str() {
                        "active" => false,
                        "revoked" => true,
                        _ => return Err(Error::Unavailable),
                    };
                    return Ok(Some(Record {
                        id: snapshot.entitlement_id,
                        revoked,
                        revision: right.head,
                        from: snapshot.effective_from.unix_timestamp(),
                        until: snapshot.effective_until.map(|until| until.unix_timestamp()),
                        lease_policy: LEASE_POLICY.into(),
                    }));
                }
                if last_page {
                    return Ok(None);
                }
                offset = offset
                    .checked_add(MAX_PAGE_SIZE)
                    .ok_or(Error::Unavailable)?;
            }
        })
    }
}

#[cfg(test)]
#[path = "entitlement_profile_b_tests.rs"]
mod tests;
