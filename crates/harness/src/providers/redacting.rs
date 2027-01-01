//! A provider that removes credentials from a request before it is sent.
//!
//! Tool results are cleaned where they are made. This is the last check, at
//! the one door to the model, for everything that reaches a request another
//! way: the task text, the system prompt, a summary, and whatever a later
//! change adds. What it finds is not added to the redactor's count: the
//! same message is sent again with every later request.

use std::sync::Arc;

use async_trait::async_trait;

use super::{ModelProvider, ModelRequest, ModelStream};
use crate::Result;
use crate::engine::{ContentBlock, Role};
use crate::secrets::redactor::Redactor;

/// Wraps a provider. The system prompt and every user message of a request
/// go through the redactor; what the model wrote itself is sent back as it
/// was, because some dialects reject a changed reply.
pub struct RedactingProvider {
    inner: Arc<dyn ModelProvider>,
    redactor: Arc<Redactor>,
}

impl RedactingProvider {
    pub fn new(inner: Arc<dyn ModelProvider>, redactor: Arc<Redactor>) -> Self {
        Self { inner, redactor }
    }
}

#[async_trait]
impl ModelProvider for RedactingProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn stream(&self, mut request: ModelRequest) -> Result<ModelStream> {
        if let Some(system) = &mut request.system {
            self.redactor.redact_uncounted(system);
        }
        for message in &mut request.messages {
            if message.role != Role::User {
                continue;
            }
            for block in &mut message.content {
                match block {
                    ContentBlock::Text(text) => {
                        self.redactor.redact_uncounted(text);
                    }
                    ContentBlock::ToolResult(result) => {
                        self.redactor.redact_uncounted(&mut result.content);
                    }
                    ContentBlock::ToolCall(_) | ContentBlock::Opaque(_) => {}
                }
            }
        }
        self.inner.stream(request).await
    }
}
