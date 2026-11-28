//! `relay-core`: canonical IR, two-tier persistent store, context synchronization, and
//! bidirectional adapters for cross-harness coding sessions.

pub mod adapters;
pub mod ir;
pub mod manifest;
pub mod store;
pub mod sync;

use thiserror::Error;

/// Unified error type for `relay-core`.
#[derive(Debug, Error)]
pub enum RelayError {
    /// Underlying filesystem or I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization/deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// YAML serialization/deserialization error.
    #[error("YAML error: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
    /// SQLite database error.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Requested session was not found.
    #[error("session not found: {0}")]
    SessionNotFound(String),
    /// Unknown or unavailable harness identifier.
    #[error("unknown harness: {0}")]
    UnknownHarness(String),
    /// Invalid or malformed native session data.
    #[error("invalid data: {0}")]
    InvalidData(String),
}

/// Convenience result alias for `relay-core`.
pub type Result<T> = std::result::Result<T, RelayError>;
