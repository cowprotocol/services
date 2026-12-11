//! Infrastructure layer: concrete implementations of the orderbook's external
//! dependencies (configuration, database, HTTP API, observability).

pub mod api;
pub mod config;
pub mod db;
pub mod observe;
pub mod prices;
pub mod quoter;
pub mod symbols;
pub mod verifier;

pub use self::api::Api;
