//! One adapter per benchmark.
//!
//! `local` reads task files from a directory. `terminal_bench` reads a
//! Terminal-Bench 2 dataset. The other two are candidates named in the spec.
//! Their dataset versions and scoring rules are not confirmed yet, so each is
//! a stub.

pub mod cybench;
pub mod local;
pub mod swe_bench;
pub mod terminal_bench;

pub use cybench::Cybench;
pub use local::LocalTasks;
pub use swe_bench::SweBench;
pub use terminal_bench::TerminalBench;
