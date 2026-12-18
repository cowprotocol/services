//! Reads a configuration override while a service runs.
//!
//! [`spawn`] keeps reading the override that
//! [`configs::dynamic::DynamicConfig`] points to, applies it with
//! [`configs::dynamic::merge`] and hands out the configuration that results
//! from it.

mod reloader;
mod source;

pub use reloader::spawn;
