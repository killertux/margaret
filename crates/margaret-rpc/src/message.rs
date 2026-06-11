//! JSON-RPC 2.0 wire envelopes.
//!
//! These types are internal to the transport: callers work with typed params
//! and results via [`Peer`](crate::Peer), never with these directly.

use serde::{Deserialize, Serialize};

use crate::error::RpcError;

/// The mandatory `"jsonrpc": "2.0"` version tag.
pub(crate) const JSONRPC_VERSION: &str = "2.0";

/// An outgoing request or notification (notification when `id` is `None`).
#[derive(Debug, Serialize)]
pub(crate) struct Outgoing<'a> {
    pub jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub method: &'a str,
    pub params: serde_json::Value,
}

/// An outgoing response (success when `error` is `None`).
#[derive(Debug, Serialize)]
pub(crate) struct OutgoingResponse {
    pub jsonrpc: &'static str,
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl OutgoingResponse {
    pub fn success(id: i64, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION,
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn failure(id: i64, error: RpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION,
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// A single inbound frame, before classification.
///
/// JSON-RPC overloads one object shape for requests, notifications, and
/// responses; we deserialize permissively and classify in [`Incoming::classify`].
#[derive(Debug, Deserialize)]
pub(crate) struct Incoming {
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub params: Option<serde_json::Value>,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<RpcError>,
}

/// The classified meaning of an inbound frame.
pub(crate) enum Frame {
    Request {
        id: i64,
        method: String,
        params: serde_json::Value,
    },
    Notification {
        method: String,
        params: serde_json::Value,
    },
    Response {
        id: i64,
        outcome: Result<serde_json::Value, RpcError>,
    },
}

impl Incoming {
    /// Classify the frame, or return `None` if it matches no valid shape.
    pub fn classify(self) -> Option<Frame> {
        let params = self.params.unwrap_or(serde_json::Value::Null);
        match (self.method, self.id) {
            (Some(method), Some(id)) => Some(Frame::Request { id, method, params }),
            (Some(method), None) => Some(Frame::Notification { method, params }),
            (None, Some(id)) => {
                let outcome = match self.error {
                    Some(err) => Err(err),
                    None => Ok(self.result.unwrap_or(serde_json::Value::Null)),
                };
                Some(Frame::Response { id, outcome })
            }
            (None, None) => None,
        }
    }
}
