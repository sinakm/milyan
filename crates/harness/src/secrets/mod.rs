//! Secrets: credentials are applied to requests, never handed out.

pub mod broker;
pub mod redactor;

use std::fmt;

use async_trait::async_trait;

use crate::Result;
use crate::engine::TenantId;

/// The name of a secret, as written in config. Never the value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretRef(String);

impl SecretRef {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn name(&self) -> &str {
        &self.0
    }
}

/// Marks where a credential goes in a header value. The caller writes
/// `Bearer {secret}`; the broker swaps the marker for the value.
pub const SECRET_PLACEHOLDER: &str = "{secret}";

/// An outbound HTTP request a credential can be added to.
#[derive(Clone, PartialEq, Eq)]
pub struct OutboundRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// Prints header names only. A header value may be a credential, and debug
/// output ends up in logs.
impl fmt::Debug for OutboundRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("OutboundRequest")
            .field("url", &self.url)
            .field("header_names", &names)
            .finish()
    }
}

/// Holds credentials and adds them to outbound requests.
///
/// There is no method that returns a secret's value. Code outside this module
/// cannot read one, so it cannot leak one into a prompt or a log.
#[async_trait]
pub trait SecretBroker: Send + Sync {
    /// Puts the named credential into every header value that holds
    /// [`SECRET_PLACEHOLDER`]. Fails if the secret does not exist, belongs to
    /// another tenant, or no header holds the placeholder.
    async fn apply(
        &self,
        tenant: &TenantId,
        secret: &SecretRef,
        request: &mut OutboundRequest,
    ) -> Result<()>;

    /// Sets the environment variable `variable` of a child process that is
    /// about to start to the named credential. For a tool server that reads
    /// its credential from its environment. Fails if the secret does not
    /// exist or belongs to another tenant.
    async fn apply_env(
        &self,
        tenant: &TenantId,
        secret: &SecretRef,
        variable: &str,
        process: &mut tokio::process::Command,
    ) -> Result<()>;

    /// Tells the redactor the value of the named secret now, before its
    /// first use, so that it is found in text from the start of a session.
    /// A secret that does not exist is passed over: the request that needs
    /// it reports that. A broker without a redactor does nothing.
    async fn watch(&self, _tenant: &TenantId, _secret: &SecretRef) {}
}
