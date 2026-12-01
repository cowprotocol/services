use {
    serde::{Deserialize, Deserializer, Serialize},
    std::{fmt, ops::Deref},
    url::Url,
};

/// A URL whose `Debug` output is only its host, because the rest of a URL can
/// hold credentials. It (de)serializes as the full URL.
#[derive(Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(transparent)]
pub struct PartiallyRedactedUrl(pub Url);

impl fmt::Debug for PartiallyRedactedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.0.host_str().unwrap_or_default(), f)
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

/// Strips `url` down to its scheme, host and port, for a URL that gets printed
/// outside a [`PartiallyRedactedUrl`], such as the one in a `reqwest::Error`.
pub fn redact_url(url: &mut Url) {
    url.set_path("");
    url.set_query(None);
    url.set_fragment(None);
    // Only fails for URLs without a host, which have no credentials to drop.
    let _ = url.set_username("");
    let _ = url.set_password(None);
}

/// Deserialize a URL and make sure its path ends with a slash.
pub fn deserialize_url_with_trailing_slash<'de, D>(deserializer: D) -> Result<Url, D::Error>
where
    D: Deserializer<'de>,
{
    let mut url = Url::deserialize(deserializer)?;
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        serde::de::value::{Error, StrDeserializer},
    };

    #[test]
    fn appends_trailing_slash_when_missing() {
        let de = StrDeserializer::<Error>::new("http://localhost:8001/api");
        let url: Url = deserialize_url_with_trailing_slash(de).unwrap();
        assert_eq!(url.as_str(), "http://localhost:8001/api/");
        assert_eq!(
            url.join("solve").unwrap().as_str(),
            "http://localhost:8001/api/solve"
        );
    }

    #[test]
    fn partially_redacted_url_debug_is_only_the_host() {
        let url: PartiallyRedactedUrl =
            serde_json::from_str(r#""https://user:SECRET@node.example/v2/SECRET?k=SECRET""#)
                .unwrap();
        assert_eq!(format!("{url:?}"), r#""node.example""#);
        assert!(url.as_str().contains("SECRET"));

        let mut url = url.0;
        redact_url(&mut url);
        assert_eq!(url.as_str(), "https://node.example/");
    }

    #[test]
    fn keeps_existing_trailing_slash() {
        let de = StrDeserializer::<Error>::new("http://localhost:8001/api/");
        let url: Url = deserialize_url_with_trailing_slash(de).unwrap();
        assert_eq!(url.as_str(), "http://localhost:8001/api/");
    }
}
