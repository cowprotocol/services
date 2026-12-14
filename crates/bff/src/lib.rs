//! Client for the API of the BFF (<https://github.com/cowprotocol/bff>).
//!
//! [`Client`] keeps the values that it fetches in a cache. A background task
//! fetches each cached value again at an interval.

mod api;
mod client;
mod config;
mod deduplicated;
mod permits;

pub use {
    client::Client,
    config::{CacheConfig, Config},
};
