use oteryn_payments::{Amount, IntentState};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::staff_actions::AuditChange;

/// Typed projections for the commerce portion of the shared staff audit.
#[derive(Debug)]
pub enum CommerceAudit {
    CatalogOfferProposal {
        target: Uuid,
        base: String,
        proposal: String,
        source: String,
        offer: String,
        price: i64,
    },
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
    ServiceRefundRequest {
        id: Uuid,
        unit: Uuid,
        command: &'static str,
        coins: i64,
    },
    ValueDecision {
        id: Uuid,
        target: Uuid,
        proposer: Uuid,
        change: ValueDecision,
    },
}

#[derive(Debug)]
pub enum ValueDecision {
    TransferReversalApproved {
        ledger: Uuid,
        reason_sha256: String,
    },
    TransferReversalCancelled,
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
    /// Game was asked to give the service up; no coins moved.
    ServiceRefundRequested {
        operation: Uuid,
    },
    /// `credited` is lower than `owed` when a purchase that paid for the service
    /// was itself reversed and its recovery is not recorded.
    ServiceRefundPaid {
        owed: i64,
        credited: i64,
        ledger: Uuid,
    },
    ServiceRefundCancelled {
        command: &'static str,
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
            | Self::CheckoutReview { id, .. }
            | Self::RefundApproval { id, .. }
            | Self::RefundCancellation { id, .. }
            | Self::RefundRequest { id, .. }
            | Self::ServiceRefundRequest { id, .. }
            | Self::ValueDecision { id, .. } => *id,
            _ => Uuid::now_v7(),
        }
    }

    pub(crate) fn project(self) -> (&'static str, Uuid, Value, Value) {
        match self {
            Self::CatalogOfferProposal {
                target,
                base,
                proposal,
                source,
                offer,
                price,
            } => (
                "store.catalog.offer.staged",
                target,
                json!({"revision": base, "offer": null}),
                json!({"revision": proposal, "source_offer": source, "offer": offer, "unit_price": price}),
            ),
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
            Self::ServiceRefundRequest {
                id,
                unit,
                command,
                coins,
            } => (
                "commerce.requested",
                unit,
                json!({"pending": false}),
                json!({"pending": true, "operation": id, "command": command, "coins": coins}),
            ),
            Self::ValueDecision {
                id,
                target,
                proposer,
                change,
            } => {
                let (action, command, result) = match change {
                    ValueDecision::TransferReversalApproved {
                        ledger,
                        reason_sha256,
                    } => (
                        "commerce.approved",
                        "reverse_transfer",
                        json!({"operation": ledger, "reason_sha256": reason_sha256}),
                    ),
                    ValueDecision::TransferReversalCancelled => (
                        "commerce.cancelled",
                        "reverse_transfer",
                        json!({"status": "cancelled"}),
                    ),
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
                    ValueDecision::ServiceRefundRequested { operation } => (
                        "commerce.approved",
                        "request_service_refund",
                        json!({"operation": operation}),
                    ),
                    ValueDecision::ServiceRefundPaid {
                        owed,
                        credited,
                        ledger,
                    } => (
                        "commerce.approved",
                        "pay_service_refund",
                        json!({"coins": owed, "credited": credited, "operation": ledger}),
                    ),
                    ValueDecision::ServiceRefundCancelled { command } => (
                        "commerce.cancelled",
                        command,
                        json!({"status": "cancelled"}),
                    ),
                };
                (
                    action,
                    target,
                    json!({"pending": true}),
                    json!({"pending": false, "operation": id, "requested_by": proposer,
                           "command": command, "result": result}),
                )
            }
        }
    }
}
