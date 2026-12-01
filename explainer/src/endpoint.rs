//! Model endpoint validation. Only loopback endpoints are accepted in this release.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use url::Url;

/// Why an endpoint was refused. The text never repeats the endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointError {
    NotAUrl,
    Scheme,
    Credentials,
    QueryOrFragment,
    NoHost,
    Remote,
    Path,
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAUrl => "the model endpoint is not a valid URL",
            Self::Scheme => "the model endpoint must use http or https",
            Self::Credentials => "the model endpoint must not contain a user name or password",
            Self::QueryOrFragment => "the model endpoint must not have a query or a fragment",
            Self::NoHost => "the model endpoint has no host",
            Self::Remote => "remote model endpoints are not enabled in this release",
            Self::Path => "the model endpoint path must start with /v1/",
        })
    }
}

impl std::error::Error for EndpointError {}

/// An endpoint that passed validation: a literal loopback address (or `localhost`, taken as
/// both loopback addresses without any lookup), an explicit port and a `/v1/` path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    url: Url,
    addrs: Vec<SocketAddr>,
}

impl Endpoint {
    pub fn parse(text: &str) -> Result<Self, EndpointError> {
        let url = Url::parse(text).map_err(|_| EndpointError::NotAUrl)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(EndpointError::Scheme);
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(EndpointError::Credentials);
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(EndpointError::QueryOrFragment);
        }
        let port = url.port_or_known_default().ok_or(EndpointError::NoHost)?;
        let ips: Vec<IpAddr> = match url.host().ok_or(EndpointError::NoHost)? {
            url::Host::Ipv4(ip) if ip.is_loopback() => vec![IpAddr::V4(ip)],
            url::Host::Ipv6(ip) if ip == Ipv6Addr::LOCALHOST => vec![IpAddr::V6(ip)],
            // Exactly the name `localhost`; a trailing dot or any other name is remote.
            url::Host::Domain("localhost") => {
                vec![
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    IpAddr::V6(Ipv6Addr::LOCALHOST),
                ]
            }
            url::Host::Domain(_) | url::Host::Ipv4(_) | url::Host::Ipv6(_) => {
                return Err(EndpointError::Remote)
            }
        };
        if !url.path().starts_with("/v1/") {
            return Err(EndpointError::Path);
        }
        let addrs = ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect();
        Ok(Self { url, addrs })
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    /// The loopback socket addresses to connect to, in order.
    pub fn addrs(&self) -> &[SocketAddr] {
        &self.addrs
    }

    /// The name the URL uses, for the client's address override.
    pub fn host_name(&self) -> &str {
        self.url.host_str().unwrap_or("")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(text: &str) -> Endpoint {
        Endpoint::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    fn refused(text: &str) -> EndpointError {
        Endpoint::parse(text).expect_err(text)
    }

    #[test]
    fn loopback_literals_and_localhost_are_accepted() {
        assert_eq!(
            ok("http://127.0.0.1:8091/v1/chat/completions").addrs(),
            &["127.0.0.1:8091".parse().unwrap()]
        );
        assert_eq!(
            ok("http://127.5.6.7/v1/x").addrs(),
            &["127.5.6.7:80".parse().unwrap()]
        );
        assert_eq!(
            ok("http://[::1]:9/v1/x").addrs(),
            &["[::1]:9".parse().unwrap()]
        );
        assert_eq!(
            ok("https://127.0.0.1/v1/x").addrs(),
            &["127.0.0.1:443".parse().unwrap()]
        );
        assert_eq!(
            ok("http://localhost:8091/v1/x").addrs(),
            &[
                "127.0.0.1:8091".parse().unwrap(),
                "[::1]:8091".parse().unwrap()
            ]
        );
        assert_eq!(ok("http://LOCALHOST:1/v1/x").addrs().len(), 2);
    }

    #[test]
    fn every_other_host_is_remote() {
        for text in [
            "http://8.8.8.8/v1/x",
            "http://10.0.0.1/v1/x",
            "http://192.168.1.2/v1/x",
            "http://0.0.0.0/v1/x",
            "http://[2001:db8::1]/v1/x",
            "http://[::]/v1/x",
            "http://[::ffff:8.8.8.8]/v1/x",
            "http://example.com/v1/x",
            "http://localhost.evil.test/v1/x",
            "http://127.0.0.1.nip.io/v1/x",
            "http://localhost./v1/x",
            "http://evil.test.localhost/v1/x",
        ] {
            assert_eq!(refused(text), EndpointError::Remote, "{text}");
        }
        assert_eq!(
            refused("http://example.com/v1/x").to_string(),
            "remote model endpoints are not enabled in this release"
        );
    }

    #[test]
    fn shape_rules_are_enforced() {
        assert_eq!(refused("ftp://127.0.0.1/v1/x"), EndpointError::Scheme);
        assert_eq!(
            refused("http://user@127.0.0.1/v1/x"),
            EndpointError::Credentials
        );
        assert_eq!(
            refused("http://u:p@127.0.0.1/v1/x"),
            EndpointError::Credentials
        );
        assert_eq!(
            refused("http://127.0.0.1/v1/x?a=1"),
            EndpointError::QueryOrFragment
        );
        assert_eq!(
            refused("http://127.0.0.1/v1/x#f"),
            EndpointError::QueryOrFragment
        );
        assert_eq!(refused("http://127.0.0.1/"), EndpointError::Path);
        assert_eq!(refused("http://127.0.0.1/v1"), EndpointError::Path);
        assert_eq!(refused("http://127.0.0.1/v2/x"), EndpointError::Path);
        assert_eq!(refused("http://127.0.0.1/v1/../x"), EndpointError::Path);
        assert_eq!(refused("nonsense"), EndpointError::NotAUrl);
        assert_eq!(
            refused("http://127.0.0.1:99999/v1/x"),
            EndpointError::NotAUrl
        );
    }

    #[test]
    fn errors_never_repeat_the_endpoint() {
        let text = "http://secret-name.example/v1/x?key=abc";
        let shown = refused(text).to_string();
        assert!(!shown.contains("secret") && !shown.contains("abc"));
    }
}
