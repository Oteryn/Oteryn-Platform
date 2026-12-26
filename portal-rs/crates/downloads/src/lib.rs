//! Client release channels and TUF metadata (design T35).

mod browser;
mod domain;
mod http;
mod storage;
mod verification;

pub use domain::*;
pub use http::{router, router_with_channel_policy};
pub use storage::Downloads;

pub mod admin;
pub mod command;
