//! Store catalogue, purchase, delivery and premium/loyalty snapshots over the store wire (design T27–T30, T32).
pub mod account;
pub mod catalog;
pub mod codes;
pub mod entitlement_config;
pub mod entitlement_issuance;

#[cfg(test)]
mod entitlement_ledger;
pub mod premium;

pub mod loyalty;

pub mod purchase;

pub mod delivery;
pub mod web;
pub mod web_entitlements;
pub mod web_orders;

/// Shared portal navigation registration.
pub mod navigation;

#[cfg(test)]
mod begin_guard_tests;

#[cfg(test)]
mod property_tests;

pub mod entitlement_read;
pub mod entitlement_profile_b;
