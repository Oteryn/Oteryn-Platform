//! Bazaar core. No HTTP or game I/O; all monetary adapters share the SQL transaction.

mod domain;
mod lifecycle;
mod ports;
mod repository;

pub use domain::*;
pub use ports::*;
pub use repository::Bazaar;

pub mod game;

pub mod characters;
pub mod history;
pub mod items;
/// Shared portal navigation registration.
pub mod navigation;
pub mod qualification;
mod search;
pub use search::*;
mod notify;
pub use notify::*;
pub mod moderation;
pub mod stats;

mod scheduling;

mod bounded;

mod locking;

#[cfg(test)]
mod lifecycle_tests;

pub mod activity;
