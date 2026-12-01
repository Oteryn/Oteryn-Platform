//! Atlas: map tiles and markers derived from `world`, and the map viewer (design T40, T41).

pub mod tiles;

pub mod web;

pub mod delivery;
pub mod spawns;

pub mod bestiary;

/// Shared portal navigation registration.
pub mod navigation;

mod config;

mod wiki_links;
pub use wiki_links::WikiLinks;
