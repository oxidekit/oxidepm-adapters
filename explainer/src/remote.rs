//! The remote provider: Anthropic's Messages API on the hosts the manifest lists.
//!
//! The host list comes from the adapter's own manifest at build time, so the code and the
//! permission a user accepts cannot drift apart.

use std::fmt;
use std::sync::LazyLock;

use url::Url;

/// The environment variable that holds the API key. The key is never read from a file.
pub const API_KEY_VAR: &str = "OXIDEPM_EXPLAINER_API_KEY";

/// Names in the manifest's host list that only reach this machine.
const LOOPBACK_NAMES: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

static REMOTE_HOSTS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let manifest: serde_json::Value = serde_json::from_str(include_str!("../manifest.json"))
        .expect("the adapter manifest is valid JSON");
    manifest["permissions"]["network"]["hosts"]
        .as_array()
        .expect("the adapter manifest lists its hosts")
        .iter()
        .map(|host| {
            host.as_str()
                .expect("every manifest host is a string")
                .to_owned()
        })
        .filter(|host| !LOOPBACK_NAMES.contains(&host.as_str()))
        .collect()
});

/// The remote hosts a provider may connect to: the manifest's hosts minus the loopback names.
pub fn remote_hosts() -> &'static [String] {
    &REMOTE_HOSTS
}

/// The only path the remote provider posts to.
pub const MESSAGES_PATH: &str = "/v1/messages";

/// Why a remote endpoint was refused. The text never repeats the endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteEndpointError {
    NotAUrl,
    NotHttps,
    Credentials,
    QueryOrFragment,
    Port,
    HostNotAllowed,
    Path,
}

impl fmt::Display for RemoteEndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAUrl => "the remote model endpoint is not a valid URL",
            Self::NotHttps => "the remote model endpoint must use https",
            Self::Credentials => {
                "the remote model endpoint must not contain a user name or password"
            }
            Self::QueryOrFragment => {
                "the remote model endpoint must not have a query or a fragment"
            }
            Self::Port => "the remote model endpoint must use the default https port",
            Self::HostNotAllowed => {
                "the remote model endpoint host is not in the adapter's host list"
            }
            Self::Path => "the remote model endpoint path must be /v1/messages",
        })
    }
}

impl std::error::Error for RemoteEndpointError {}

/// A remote endpoint that passed validation: https on the default port, a host from the
/// manifest list, and the Messages API path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteEndpoint {
    url: Url,
}

impl RemoteEndpoint {
    pub fn parse(text: &str) -> Result<Self, RemoteEndpointError> {
        let url = Url::parse(text).map_err(|_| RemoteEndpointError::NotAUrl)?;
        if url.scheme() != "https" {
            return Err(RemoteEndpointError::NotHttps);
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(RemoteEndpointError::Credentials);
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(RemoteEndpointError::QueryOrFragment);
        }
        // The URL parser drops an explicit default port, so any port left is another one.
        if url.port().is_some() {
            return Err(RemoteEndpointError::Port);
        }
        if !host_allowed(&url) {
            return Err(RemoteEndpointError::HostNotAllowed);
        }
        if url.path() != MESSAGES_PATH {
            return Err(RemoteEndpointError::Path);
        }
        Ok(Self { url })
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    /// The host name, one of `remote_hosts()`.
    pub fn host(&self) -> &str {
        self.url.host_str().unwrap_or("")
    }
}

/// True when the URL names, as a domain, exactly one of the manifest's remote hosts.
fn host_allowed(url: &Url) -> bool {
    matches!(url.host(), Some(url::Host::Domain(name)) if remote_hosts().iter().any(|h| h == name))
}
