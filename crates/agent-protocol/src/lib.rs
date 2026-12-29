//! Versioned public types shared by the CLI, MCP adapter, daemon and core adapter.
//! Nothing in this crate knows about MaaCore or `maa-cli` internals.

pub mod battle;
pub mod config;
pub mod envelope;
pub mod error;
pub mod http_client;
pub mod types;
pub mod util;

pub use envelope::{Envelope, Meta};
pub use error::{codes, AgentResult, ErrorBody, Evidence};
pub use util::{canonical_json, millis_to_rfc3339, new_id, new_token, now_millis, now_rfc3339, sha256_hex};
