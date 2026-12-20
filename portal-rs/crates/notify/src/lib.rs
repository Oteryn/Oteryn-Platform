//! E-mail outbox and in-client notifications (design T36).
mod service;
pub use service::*;

pub mod smtp;

mod forum;
mod news_endpoint;
pub use news_endpoint::{UNSUBSCRIBE_PROBE_READY, UNSUBSCRIBE_PROBE_TOKEN};

pub mod money_events;
pub mod operational;

#[cfg(test)]
mod money_events_tests;
