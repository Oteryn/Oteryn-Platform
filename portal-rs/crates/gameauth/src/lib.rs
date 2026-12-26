//! OAuth PKCE, device sessions, game tickets, native admission and Ed25519 grants (design T16–T21).

pub mod admission;
pub mod devices;
pub mod event_instances;
pub mod evidence;
pub mod locator;
pub mod refusal_log;
pub mod runtime;

pub mod keys;
pub mod oauth;
pub mod scopes;
pub mod tickets;

pub mod accept;
mod blocking;
