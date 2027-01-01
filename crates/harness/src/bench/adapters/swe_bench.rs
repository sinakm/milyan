//! Adapter for SWE-bench: fix a real GitHub issue; scored by the repository's tests.

use async_trait::async_trait;

use crate::bench::{BenchAdapter, Task};
use crate::sandbox::Sandbox;
use crate::{Error, Result};

/// Stub: `tasks` and `score` return `NotImplemented`.
#[derive(Debug, Clone, Default)]
pub struct SweBench;

impl SweBench {
    pub const NAME: &'static str = "swe-bench";

    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl BenchAdapter for SweBench {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn tasks(&self) -> Result<Vec<Task>> {
        Err(Error::NotImplemented("swe-bench adapter"))
    }

    async fn score(&self, _task: &Task, _sandbox: &dyn Sandbox) -> Result<bool> {
        Err(Error::NotImplemented("swe-bench adapter"))
    }
}
