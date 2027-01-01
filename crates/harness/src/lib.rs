//! Milyan: an agent harness.
//!
//! This crate is the control plane. One process runs one session: it talks to
//! the model, routes tool calls, enforces guardrails and records telemetry.
//! Code the model writes never runs here; it runs in a sandbox.
//!
//! Each module below owns one trait. What works today: the OpenAI-dialect
//! provider, the local sandbox, the four built-in tools, the session loop and
//! the guardrail pipeline. The rest are stubs that return a fixed value or
//! `Error::NotImplemented`. See the README for the build order.

pub mod a2a;
pub mod bench;
pub mod config;
pub mod context;
pub mod engine;
pub mod error;
pub mod guardrails;
pub mod mcp;
pub mod providers;
pub mod sandbox;
pub mod secrets;
pub mod telemetry;
pub mod tools;
pub mod wiring;

pub use error::{Error, Result};

/// Version of the harness, taken from the workspace manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
