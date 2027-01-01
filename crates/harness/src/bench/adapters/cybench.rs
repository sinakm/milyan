//! Adapter for Cybench: capture-the-flag security tasks; scored by the flag submitted.

use async_trait::async_trait;

use crate::bench::{BenchAdapter, Task};
use crate::sandbox::Sandbox;
use crate::{Error, Result};

/// Stub: `tasks` and `score` return `NotImplemented`.
#[derive(Debug, Clone, Default)]
pub struct Cybench;

impl Cybench {
    pub const NAME: &'static str = "cybench";

    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl BenchAdapter for Cybench {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn tasks(&self) -> Result<Vec<Task>> {
        Err(Error::NotImplemented("cybench adapter"))
    }

    async fn score(&self, _task: &Task, _sandbox: &dyn Sandbox) -> Result<bool> {
        Err(Error::NotImplemented("cybench adapter"))
    }
}
