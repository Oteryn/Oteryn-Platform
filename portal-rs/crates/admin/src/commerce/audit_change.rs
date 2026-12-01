use oteryn_payments::{Amount, IntentState};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::staff_actions::AuditChange;

/// Typed projections for the commerce portion of the shared staff audit.
#[derive(Debug)]
pub enum CommerceAudit {
    CatalogPriceProposal {
        target: Uuid,
        base: String,
        proposal: String,
        before: i64,
        after: i64,
    },
    CatalogActivationRequested {
        id: Uuid,
        before: Option<String>,
        after: String,
        generation: i64,
    },
    CatalogActivation {
        id: Uuid,
        before: Option<String>,
        after: String,
        generation: i64,
        requester: Uuid,
    },
    PaymentReview {
        id: Uuid,
        intent: Uuid,
        state: IntentState,
    },
    BrowserTopupRetried {
        id: Uuid,
        intent: Uuid,
        previous_job: Uuid,
        job: Uuid,
        restored_binding: bool,
    },
    CheckoutReview {
        id: Uuid,
        order: Uuid,
        version: String,
    },
    RefundApproval {
        id: Uuid,
        intent: Uuid,
        proposer: Uuid,
        amount: Amount,
        queued: bool,
        partial: bool,
        coins: Option<i64>,
    },
    RefundCancellation {
        id: Uuid,
        intent: Uuid,
        proposer: Uuid,
        coins: Option<i64>,
    },
    RefundRequest {
        id: Uuid,
        intent: Uuid,
        amount: Amount,
    },
    ValueDecision {
        id: Uuid,
        account: Uuid,
        proposer: Uuid,
        change: ValueDecision,
    },
}

#[derive(Debug)]
pub enum ValueDecision {
    WalletApproved {
        coins: i64,
        ledger: Uuid,
    },
    WalletCancelled {
        coins: i64,
    },
    PremiumApproved {
        days: u16,
        entitlement: Uuid,
        revision: i64,
    },
    PremiumCancelled {
        days: u16,
    },
}

impl From<CommerceAudit> for AuditChange {
    fn from(change: CommerceAudit) -> Self {
        Self::Commerce(change)
    }
}

impl CommerceAudit {
    pub(crate) fn request_id(&self) -> Uuid {
        match self {
            Self::CatalogActivationRequested { id, .. }
            | Self::CatalogActivation { id, .. }
            | Self::PaymentReview { id, .. }
            | Self::BrowserTopupRetried { id, .. }
            | Self::CheckoutReview { id, .. }
            | Self::RefundApproval { id, .. }
            | Self::RefundCancellation { id, .. }
            | Self::RefundRequest { id, .. }
            | Self::ValueDecision { id, .. } => *id,
            _ => Uuid::now_v7(),
        }
    }

    pub(crate) fn project(self) -> (&'static str, Uuid, Value, Value) {
        match self {
            Self::CatalogPriceProposal {
                target,
                base,
                proposal,
                before,
                after,
            } => (
                "store.catalog.price.staged",
                target,
                json!({"revision": base, "unit_price": before}),
                json!({"revision": proposal, "unit_price": after}),
            ),
            Self::CatalogActivationRequested {
                id,
                before,
                after,
                generation,
            } => (
                "store.catalog.activation_requested",
                id,
                json!({"revision": before, "generation": generation}),
                json!({"requested_revision": after}),
            ),
            Self::CatalogActivation {
                id,
                before,
                after,
                generation,
                requester,
            } => (
                "store.catalog.activated",
                id,
                json!({"revision": before, "generation": generation}),
                json!({"revision": after, "requested_by": requester}),
            ),
            Self::PaymentReview { id, intent, state } => (
                "commerce.payment.reviewed",
                intent,
                json!({"payment_state": state}),
                json!({"payment_state": state, "review": id}),
            ),
            Self::BrowserTopupRetried {
                intent,
                previous_job,
                job,
                restored_binding,
                ..
            } => (
                "commerce.browser_topup.retried",
                intent,
                json!({"job": previous_job, "delivery": "exhausted"}),
                json!({"job": job, "delivery": "pending", "checkout_binding_restored": restored_binding}),
            ),
            Self::CheckoutReview { id, order, version } => (
                "commerce.checkout.reviewed",
                order,
                json!({"payment_intent_bound": false}),
                json!({"payment_intent_bound": false, "review": id, "review_version": version}),
            ),
            Self::RefundApproval {
                id,
                intent,
                proposer,
                amount,
                queued,
                partial,
                coins,
            } => {
                let mut result = json!({"intent": intent, "amount": amount.minor_units, "currency": amount.currency, "queued": queued});
                if let Some(coins) = coins {
                    result["coins"] = json!(coins);
                }
                (
                    "commerce.approved",
                    intent,
                    json!({"pending": true}),
                    json!({"pending": false, "operation": id, "requested_by": proposer,
                           "command": if partial { "refund_coins" } else { "refund" }, "result": result}),
                )
            }
            Self::RefundCancellation {
                id,
                intent,
                proposer,
                coins,
            } => {
                let mut after = json!({"pending": false, "operation": id, "requested_by": proposer,
                    "command": if coins.is_some() { "refund_coins" } else { "refund" }, "status": "cancelled"});
                if let Some(coins) = coins {
                    after["coins"] = json!(coins);
                }
                (
                    "commerce.cancelled",
                    intent,
                    json!({"pending": true}),
                    after,
                )
            }
            Self::RefundRequest { id, intent, amount } => (
                "commerce.requested",
                intent,
                json!({"pending": false}),
                json!({"pending": true, "operation": id, "command": "refund",
                       "amount": amount.minor_units, "currency": amount.currency}),
            ),
            Self::ValueDecision {
                id,
                account,
                proposer,
                change,
            } => {
                let (action, command, result) = match change {
                    ValueDecision::WalletApproved { coins, ledger } => (
                        "commerce.approved",
                        "adjust",
                        json!({"coins": coins, "operation": ledger}),
                    ),
                    ValueDecision::WalletCancelled { coins } => (
                        "commerce.cancelled",
                        "adjust",
                        json!({"coins": coins, "status": "cancelled"}),
                    ),
                    ValueDecision::PremiumApproved {
                        days,
                        entitlement,
                        revision,
                    } => (
                        "commerce.approved",
                        "grant",
                        json!({"days": days, "entitlement": entitlement, "revision": revision}),
                    ),
                    ValueDecision::PremiumCancelled { days } => (
                        "commerce.cancelled",
                        "grant",
                        json!({"days": days, "status": "cancelled"}),
                    ),
                };
                (
                    action,
                    account,
                    json!({"pending": true}),
                    json!({"pending": false, "operation": id, "requested_by": proposer,
                           "command": command, "result": result}),
                )
            }
        }
    }
}
