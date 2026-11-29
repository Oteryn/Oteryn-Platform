//! E-mail outbox and in-client notifications (design T36).
mod service;
pub use service::*;

pub mod smtp;

mod forum;

pub mod money_events;
pub mod operational;

#[cfg(test)]
mod money_events_tests;
