//! Changing parts of the configuration while a service runs.
//!
//! A service starts with its static configuration, a TOML file. An *override*
//! is a second TOML document that sets some of the same keys and is published
//! by an automated process. [`merge`] applies it to the static configuration.
//!
//! The static configuration decides how far an override reaches: it lists the
//! settings an override may change ([`AllowList`]). An override that sets
//! anything else is rejected as a whole.

mod merge;
mod path;

pub use {
    merge::{Merged, merge},
    path::{AllowList, Path, Pattern},
};

/// Why an override is not applied.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Error {
    #[error("`{0}` is not a setting an override may change")]
    NotAllowed(Path),
    #[error(
        "`{0}` is a table or a list of named tables in only one of the static configuration and \
         the override"
    )]
    Mismatch(Path),
    #[error("the static configuration has several entries named `{0}`")]
    Ambiguous(Path),
    #[error("the override has several entries named `{0}`")]
    Duplicate(Path),
}
