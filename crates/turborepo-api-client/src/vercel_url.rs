//! The one policy for deciding whether a URL belongs to Vercel.
//!
//! Client callers use [`is_vercel_origin`] and [`is_vercel_url`] to recognize
//! a Vercel-served URL. Saved Vercel credentials use the stricter
//! [`is_approved_vercel_destination`] boundary, which is a subset of the same
//! policy.

use url::Url;

use crate::{Credential, Error, Result};

/// The default Vercel API URL.
pub const DEFAULT_API_URL: &str = "https://api.vercel.com";

fn is_vercel_host(host: &str) -> bool {
    host == "vercel.com" || host.ends_with(".vercel.com")
}

/// Whether `url` is an HTTPS origin on a Vercel host, with no credentials in
/// the URL and on the default port.
pub fn is_vercel_origin(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url.host_str().is_some_and(is_vercel_host)
}

/// Whether `url` is a trusted Vercel URL.
pub fn is_vercel_url(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .is_some_and(|url| is_vercel_origin(&url))
}

/// Only these exact HTTPS origins may receive automatically loaded Vercel
/// credentials.
pub fn is_approved_vercel_destination(url: &Url) -> bool {
    matches!(url.host_str(), Some("vercel.com" | "api.vercel.com")) && is_vercel_origin(url)
}

pub fn validate_credential_destination(credential: &Credential, url: &Url) -> Result<()> {
    if credential.is_saved_vercel() && !is_approved_vercel_destination(url) {
        return Err(Error::SavedVercelCredentialDestination);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::{DEFAULT_API_URL, is_approved_vercel_destination, is_vercel_origin, is_vercel_url};

    #[test]
    fn trusted_vercel_urls_are_https_vercel_origins_without_userinfo() {
        assert!(is_vercel_url(DEFAULT_API_URL));
        for approved in [
            "https://vercel.com",
            "https://api.vercel.com",
            "https://vercel.com/api",
            "https://vercel.com:443/path",
            "https://preview.vercel.com/login",
            "https://Vercel.COM/api",
        ] {
            assert!(is_vercel_url(approved), "{approved}");
        }
        for rejected in [
            "https://my-cache.example.com",
            "http://localhost:3000",
            "http://vercel.com",
            "https://notvercel.com",
            "https://vercel.com.attacker.test",
            "https://attacker.test/vercel.com",
            "https://api.vercel.com:444",
            "https://vercel.com.",
            "ftp://vercel.com",
            "not-a-url",
        ] {
            assert!(!is_vercel_url(rejected), "{rejected}");
        }
    }

    /// A URL with userinfo is not a Vercel origin for any caller. The saved
    /// token boundary and the client-caller rule previously disagreed here.
    #[test]
    fn vercel_origin_policy_rejects_userinfo() {
        for rejected in [
            "https://token@vercel.com/api",
            "https://:password@api.vercel.com",
            "https://vercel.com@evil.test",
        ] {
            let url = Url::parse(rejected).unwrap();
            assert!(!is_vercel_origin(&url), "{rejected}");
            assert!(!is_approved_vercel_destination(&url), "{rejected}");
        }
    }

    /// Client callers trust Vercel subdomains, but a saved token may only go
    /// to the exact API origins.
    #[test]
    fn saved_vercel_destinations_are_exact_https_origins() {
        assert!(is_approved_vercel_destination(
            &Url::parse(DEFAULT_API_URL).unwrap()
        ));
        for approved in [
            "https://vercel.com/api",
            "https://api.vercel.com/login",
            "https://vercel.com:443/path",
        ] {
            let url = Url::parse(approved).unwrap();
            assert!(is_approved_vercel_destination(&url), "{approved}");
        }
        for rejected in [
            "http://vercel.com/api",
            "https://vercel.com:8443",
            "https://foo.vercel.com",
            "https://vercel.com.evil.test",
            "https://vercel.com@evil.test",
            "https://user@vercel.com",
            "https://:password@api.vercel.com",
            "https://vercel.com.",
            "https://127.0.0.1",
            "ftp://vercel.com",
        ] {
            let url = Url::parse(rejected).unwrap();
            assert!(!is_approved_vercel_destination(&url), "{rejected}");
        }
        let subdomain = Url::parse("https://preview.vercel.com/login").unwrap();
        assert!(is_vercel_origin(&subdomain));
        assert!(!is_approved_vercel_destination(&subdomain));
    }
}
