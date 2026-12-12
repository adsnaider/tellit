//! Wire types shared between the `tellit-md` HTTP server and its browser frontend.
//!
//! All types in this crate are `#![no_std]` compatible (using `alloc`) and serialize to the JSON
//! and Server-Sent Events (SSE) payloads exchanged over `/api/*` endpoints.
//!
//! # Examples
//!
//! ```
//! use core::str::FromStr;
//! use tellit_md_types::{DocumentResponse, HeartbeatEvent};
//!
//! let doc = DocumentResponse {
//!     file_name: String::from("README.md"),
//!     display_path: String::from("/workspace/README.md"),
//!     content: String::from("# Hello\n"),
//!     revision: 1,
//! };
//! assert_eq!(doc.file_name, "README.md");
//! assert_eq!(HeartbeatEvent::from_str("connected")?, HeartbeatEvent::Connected);
//! # Ok::<(), tellit_md_types::UnknownHeartbeatEvent>(())
//! ```

#![no_std]

extern crate alloc;

use alloc::string::String;
use core::fmt;
use core::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Response payload returned by `GET /api/document`.
///
/// # Examples
///
/// ```
/// use tellit_md_types::DocumentResponse;
///
/// let doc = DocumentResponse {
///     file_name: String::from("notes.md"),
///     display_path: String::from("/tmp/notes.md"),
///     content: String::from("# Notes\n"),
///     revision: 1,
/// };
/// let json = serde_json::to_string(&doc)?;
/// assert!(json.contains(r#""fileName":"notes.md""#));
/// assert!(json.contains(r#""displayPath":"/tmp/notes.md""#));
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentResponse {
    /// Base filename of the target Markdown document (for example `"README.md"`).
    pub file_name: String,
    /// Display path shown in the viewer header and window subtitle.
    pub display_path: String,
    /// Full UTF-8 Markdown document text.
    pub content: String,
    /// Monotonic revision counter identifying the current file snapshot.
    pub revision: u64,
}

/// Server-Sent Events data payload emitted by `GET /api/heartbeat`.
///
/// # Examples
///
/// ```
/// use core::str::FromStr;
/// use tellit_md_types::HeartbeatEvent;
///
/// assert_eq!(HeartbeatEvent::Connected.as_str(), "connected");
/// assert_eq!(HeartbeatEvent::from_str("heartbeat")?, HeartbeatEvent::Ping);
/// # Ok::<(), tellit_md_types::UnknownHeartbeatEvent>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatEvent {
    /// Initial event sent immediately when a browser tab opens `/api/heartbeat`.
    Connected,
    /// Periodic keep-alive event sent while the `/api/heartbeat` stream stays open.
    Ping,
}

impl HeartbeatEvent {
    /// Returns the wire-format SSE `data:` payload string for this event.
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_md_types::HeartbeatEvent;
    ///
    /// assert_eq!(HeartbeatEvent::Connected.as_str(), "connected");
    /// assert_eq!(HeartbeatEvent::Ping.as_str(), "heartbeat");
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Ping => "heartbeat",
        }
    }
}

impl fmt::Display for HeartbeatEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an unrecognized `/api/heartbeat` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unrecognized heartbeat event payload: {payload:?}")]
pub struct UnknownHeartbeatEvent {
    /// Raw SSE `data:` string that did not match any known [`HeartbeatEvent`].
    pub payload: String,
}

impl FromStr for HeartbeatEvent {
    type Err = UnknownHeartbeatEvent;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "connected" => Ok(Self::Connected),
            "heartbeat" => Ok(Self::Ping),
            other => Err(UnknownHeartbeatEvent {
                payload: String::from(other),
            }),
        }
    }
}

/// JSON error body returned by `/api/*` endpoints on failure.
///
/// # Examples
///
/// ```
/// use tellit_md_types::ApiErrorResponse;
///
/// let err = ApiErrorResponse { error: String::from("not found") };
/// assert_eq!(serde_json::to_string(&err)?, r#"{"error":"not found"}"#);
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorResponse {
    /// Human-readable error message.
    pub error: String,
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::*;

    /// Verifies `DocumentResponse` serializes in camelCase and round-trips through JSON.
    #[test]
    fn document_response_roundtrips_camel_case_json() {
        let doc = DocumentResponse {
            file_name: String::from("README.md"),
            display_path: String::from("/repo/README.md"),
            content: String::from("# Title\n"),
            revision: 4,
        };
        let json = serde_json::to_string(&doc).unwrap();
        assert_eq!(
            json,
            r##"{"fileName":"README.md","displayPath":"/repo/README.md","content":"# Title\n","revision":4}"##
        );
        let parsed: DocumentResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, doc);
    }

    /// Verifies `HeartbeatEvent` formatting, parsing, and unknown payload rejection.
    #[test]
    fn heartbeat_event_parses_known_and_rejects_unknown_payloads() {
        assert_eq!(HeartbeatEvent::Connected.to_string(), "connected");
        assert_eq!(HeartbeatEvent::Ping.to_string(), "heartbeat");
        assert_eq!(
            HeartbeatEvent::from_str("  connected \n"),
            Ok(HeartbeatEvent::Connected)
        );
        assert_eq!(
            HeartbeatEvent::from_str("heartbeat"),
            Ok(HeartbeatEvent::Ping)
        );
        assert_eq!(
            HeartbeatEvent::from_str("unexpected"),
            Err(UnknownHeartbeatEvent {
                payload: String::from("unexpected"),
            })
        );
    }

    /// Verifies `ApiErrorResponse` round-trips through JSON.
    #[test]
    fn api_error_response_roundtrips_json() {
        let err = ApiErrorResponse {
            error: String::from("asset escapes document directory"),
        };
        let json = serde_json::to_string(&err).unwrap();
        let parsed: ApiErrorResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, err);
    }
}
