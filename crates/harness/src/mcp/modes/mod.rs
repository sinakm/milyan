//! The four MCP modes. Each is a `ToolSource` over the same upstream servers;
//! they differ in what the model sees and what each call costs in tokens.

pub mod code_mode;
pub mod deferred;
pub mod flowcortex;
pub mod regular;

pub use code_mode::CodeMode;
pub use deferred::Deferred;
pub use flowcortex::FlowCortex;
pub use regular::Regular;
