//! Transport policy for configured integration endpoints.
//!
//! Public deployments must not send credentials or signed requests over
//! plaintext HTTP. Loopback HTTP stays available for local development and
//! sidecars (`127.0.0.1`, `::1`, `localhost`); every other host requires HTTPS.

use url::Url;

/// Why an endpoint was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// Not an absolute HTTP(S) URL.
    #[error("必须是 http(s) 绝对地址")]
    InvalidUrl,
    /// Plaintext HTTP to a non-loopback host.
    #[error("非回环地址必须使用 HTTPS（只有 localhost / 127.0.0.1 / ::1 允许 HTTP）")]
    Insecure,
}

/// Validate an integration base URL against the deployment transport policy.
///
/// `https` is always accepted; `http` is accepted only for loopback hosts.
pub fn validate_base_url(raw: &str) -> Result<Url, TransportError> {
    let url = Url::parse(raw.trim()).map_err(|_| TransportError::InvalidUrl)?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback(&url) => Ok(url),
        "http" => Err(TransportError::Insecure),
        _ => Err(TransportError::InvalidUrl),
    }
}

/// `true` when the URL's host is a loopback name or IP literal.
#[must_use]
pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_is_accepted_everywhere() {
        assert!(validate_base_url("https://console.example/api").is_ok());
    }

    #[test]
    fn loopback_http_is_accepted() {
        for raw in [
            "http://127.0.0.1:8080",
            "http://localhost:9000/api",
            "http://[::1]:8080",
        ] {
            assert!(validate_base_url(raw).is_ok(), "{raw}");
        }
    }

    #[test]
    fn non_loopback_http_is_rejected() {
        for raw in [
            "http://console.example",
            "http://10.0.0.1:8080",
            "http://192.168.1.2",
            "http://[2001:db8::1]",
        ] {
            assert_eq!(
                validate_base_url(raw),
                Err(TransportError::Insecure),
                "{raw}"
            );
        }
    }

    #[test]
    fn invalid_schemes_and_relative_urls_are_rejected() {
        for raw in ["ftp://console.example", "console.example", ""] {
            assert_eq!(
                validate_base_url(raw),
                Err(TransportError::InvalidUrl),
                "{raw}"
            );
        }
    }
}
