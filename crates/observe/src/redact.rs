//! Keeps credentials out of what gets logged.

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
