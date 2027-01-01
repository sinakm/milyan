//! Messages between the harness and the toolbox daemon inside a sandbox.
//!
//! Both sides depend on this crate, so a change to a message breaks the build
//! on both sides at once. On the wire each message is one JSON object on one
//! line.
//!
//! The harness sends a [`Request`] and the toolbox answers with one
//! [`Response`] carrying the same `id`. Answers may come in another order
//! than the requests went.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Bumped on every incompatible change to the messages.
pub const PROTOCOL_VERSION: u32 = 3;

/// The largest file one message carries. The toolbox holds a whole message
/// in memory, and its memory counts as the sandbox's; the harness moves a
/// larger file another way.
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// The most a command's stdout, and the most its stderr, an answer carries.
/// The rest is dropped and the text says so.
pub const MAX_STREAM_BYTES: usize = 1024 * 1024;

/// The contents of a file. Any bytes; base64 text on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Bytes(pub Vec<u8>);

impl Serialize for Bytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD
            .decode(text)
            .map(Bytes)
            .map_err(serde::de::Error::custom)
    }
}

/// One request from the harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Chosen by the harness; the response repeats it.
    pub id: u64,
    pub op: Op,
}

/// What the toolbox is asked to do. A relative path starts at the
/// directory the toolbox was started in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum Op {
    /// Asks which protocol version the toolbox speaks. Sent first.
    Hello,
    /// Reads a whole file.
    Read { path: String },
    /// Writes a whole file, making its directory first.
    Write { path: String, content: Bytes },
    /// Runs a program. `argv[0]` is the program; no shell is involved unless
    /// the caller names one. Past `timeout_ms` the program is ended, with
    /// every process it started.
    #[serde(rename_all = "camelCase")]
    Exec {
        argv: Vec<String>,
        cwd: Option<String>,
        env: Vec<(String, String)>,
        timeout_ms: Option<u64>,
    },
    /// Ends every program whose `Exec` has no answer yet, with every process
    /// it started. The answer comes when they have ended. A process that an
    /// answered `Exec` left in the background is not touched.
    StopAll,
}

/// One answer from the toolbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    /// The `id` of the request this answers.
    pub id: u64,
    pub outcome: Outcome,
}

/// What the toolbox did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum Outcome {
    #[serde(rename_all = "camelCase")]
    Hello { protocol_version: u32 },
    /// The file that was read.
    File { content: Bytes },
    /// The file was written.
    Written,
    /// The file is larger than [`MAX_FILE_BYTES`] and was not read.
    TooLarge,
    #[serde(rename_all = "camelCase")]
    Exec {
        /// -1 when a signal ended the program.
        exit_code: i32,
        stdout: String,
        stderr: String,
        /// The program was ended because it ran past its timeout.
        timed_out: bool,
    },
    /// The programs have ended.
    Stopped,
    /// The request could not be carried out.
    Failed { message: String },
}
