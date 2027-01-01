//! The default secret broker.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;

use super::redactor::Redactor;
use super::{OutboundRequest, SECRET_PLACEHOLDER, SecretBroker, SecretRef};
use crate::engine::TenantId;
use crate::{Error, Result};

type Lookup = dyn Fn(&str) -> Option<String> + Send + Sync;

/// Resolves secret names from environment variables of the harness process.
///
/// Environment variables have no owner, so this broker ignores the tenant.
/// It suits one person on one machine; a shared deployment needs a broker
/// backed by a secret store.
#[derive(Clone)]
pub struct EnvSecretBroker {
    lookup: Arc<Lookup>,
    /// Told the value of every secret this broker reads.
    redactor: Option<Arc<Redactor>>,
}

impl EnvSecretBroker {
    /// Reads from the process environment.
    pub fn new() -> Self {
        Self::with_lookup(|name| std::env::var(name).ok())
    }

    /// Reads from the given function instead of the environment. For tests.
    pub fn with_lookup(lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        Self {
            lookup: Arc::new(lookup),
            redactor: None,
        }
    }

    /// Tells `redactor` the value of every secret this broker reads, so
    /// that the value is removed from text the model would see.
    pub fn with_redactor(mut self, redactor: Arc<Redactor>) -> Self {
        self.redactor = Some(redactor);
        self
    }
}

impl Default for EnvSecretBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for EnvSecretBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EnvSecretBroker")
    }
}

impl EnvSecretBroker {
    fn value(&self, name: &str) -> Result<String> {
        let value = (self.lookup)(name)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::Secret(format!("{name} is not set")))?;
        if let Some(redactor) = &self.redactor {
            redactor.learn(name, &value);
        }
        Ok(value)
    }
}

#[async_trait]
impl SecretBroker for EnvSecretBroker {
    async fn watch(&self, _tenant: &TenantId, secret: &SecretRef) {
        // Reading the value tells the redactor.
        let _ = self.value(secret.name());
    }

    async fn apply_env(
        &self,
        _tenant: &TenantId,
        secret: &SecretRef,
        variable: &str,
        process: &mut tokio::process::Command,
    ) -> Result<()> {
        process.env(variable, self.value(secret.name())?);
        Ok(())
    }

    async fn apply(
        &self,
        _tenant: &TenantId,
        secret: &SecretRef,
        request: &mut OutboundRequest,
    ) -> Result<()> {
        let name = secret.name();
        let value = self.value(name)?;
        // A line break in a header value would let the secret add headers.
        if value.chars().any(char::is_control) {
            return Err(Error::Secret(format!(
                "{name} holds a control character and cannot go in a header"
            )));
        }
        let mut applied = false;
        for (_, header) in &mut request.headers {
            if header.contains(SECRET_PLACEHOLDER) {
                *header = header.replace(SECRET_PLACEHOLDER, &value);
                applied = true;
            }
        }
        if applied {
            Ok(())
        } else {
            Err(Error::Secret(format!(
                "the request has no header that takes {name}"
            )))
        }
    }
}
