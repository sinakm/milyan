//! The one error type every module returns.

use std::fmt;

/// Shorthand for results inside the harness.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors the harness can return.
///
/// Variants are added as modules gain behaviour. Callers must handle new
/// variants, so the enum is marked non-exhaustive.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// A placeholder was called. The string names the missing feature.
    NotImplemented(&'static str),
    /// A config or policy file is wrong. The string says what and where.
    Config(String),
    /// A file could not be read. Holds the path and the system's message.
    Io(String),
    /// A model call failed: the endpoint refused it, the connection broke, or
    /// the reply could not be understood.
    Model(String),
    /// The sandbox could not do what was asked.
    Sandbox(String),
    /// A credential could not be applied. Holds the secret's name, never its
    /// value.
    Secret(String),
    /// The tool sources are wired wrongly.
    Tool(String),
    /// An MCP server could not be reached or did not answer.
    Mcp(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotImplemented(what) => write!(f, "not implemented: {what}"),
            Self::Config(what) => write!(f, "invalid config: {what}"),
            Self::Io(what) => write!(f, "cannot read file: {what}"),
            Self::Model(what) => write!(f, "model call failed: {what}"),
            Self::Sandbox(what) => write!(f, "sandbox error: {what}"),
            Self::Secret(what) => write!(f, "secret error: {what}"),
            Self::Tool(what) => write!(f, "tool error: {what}"),
            Self::Mcp(what) => write!(f, "MCP server error: {what}"),
        }
    }
}

impl std::error::Error for Error {}
