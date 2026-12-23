//! Transactional ledger for one coin class in integer smallest units.
//!
//! Identity and staff authorization are supplied by fail-closed adapters. HTTP
//! authentication and viewer authorization belong to the calling crate.
mod debt;
mod domain;
mod eligibility;
pub use eligibility::{safe_return_in, value_eligible_in, value_eligible_snapshot_in};
mod ledger;
mod market_inventory;
mod outgoing;
pub use debt::{
    check_payer_in, credit_in, debit_in, debit_own_use_in, outstanding_debt, unlocked_in,
};
pub use domain::*;
pub use ledger::{
    Ledger, TransferSession, read_snapshot_in, reverse_transfer_in, transfer_parties_in,
};
pub use outgoing::{
    freeze_outgoing_in, lift_recovery_hold_in, recovery_events_in, unfreeze_outgoing_in,
};
pub mod wire;

pub use ledger::{
    credit_reserved_payout_in, forfeit_reservation_to_house_in, incoming_capacity_in,
    incoming_capacity_with_topup_in, refund_listing_deposit_in, refund_store_service_in,
    release_store_service_in, reserve_incoming_in, reserve_store_service_in,
    reserved_incoming_capacity_in, store_service_credited_in, unwind_purchase_reservations_in,
};

#[cfg(test)]
mod payer_guard_tests;
#[cfg(test)]
mod property_tests;

mod maturity;
pub use maturity::{
    MaturityBalance, PurchaseCapture, PurchaseLot, PurchasePolicy, coin_maturity_enabled,
    debit_purchase_refund_in, finish_purchase_refund_in, purchase_maturity_receipt_in,
    purchase_trust_in, unspent_purchase_coins_in,
};
pub mod own_use;
pub mod store_sinks;

pub mod admin_view;

pub mod bazaar_funding;
pub mod view;

pub mod native_intent;
pub mod op_auth;
