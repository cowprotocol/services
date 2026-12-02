//! Keeps credentials out of what gets logged.

use {
    serde::{Deserialize, Serialize},
    std::{fmt, ops::Deref},
    url::Url,
};

/// A URL whose `Debug` output is only its origin (scheme, host and port),
/// because the rest of a URL can hold credentials. It (de)serializes as the
/// full URL.
#[derive(Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(transparent)]
pub struct PartiallyRedactedUrl(pub Url);

impl fmt::Debug for PartiallyRedactedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0.origin().ascii_serialization(), f)
    }
}

impl Deref for PartiallyRedactedUrl {
    type Target = Url;

    fn deref(&self) -> &Url {
        &self.0
    }
}

impl std::str::FromStr for PartiallyRedactedUrl {
    type Err = url::ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Self)
    }
}

/// Keeps only the scheme, host and port of the error's URL, because the rest
/// of a URL can hold credentials.
pub fn error_url(err: &mut reqwest::Error) {
    if let Some(url) = err.url_mut() {
        url.set_path("");
        url.set_query(None);
        url.set_fragment(None);
        // Fails only for URLs without a host, which hold no credentials.
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partially_redacted_url_debug_is_only_the_origin() {
        let url: PartiallyRedactedUrl =
            serde_json::from_str(r#""wss://user:SECRET@node.example:8546/v2/SECRET?k=SECRET""#)
                .unwrap();
        assert_eq!(format!("{url:?}"), r#""wss://node.example:8546""#);
        assert!(url.as_str().contains("SECRET"));
    }
}
