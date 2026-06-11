//! How a peer answers *inbound* requests and notifications.
//!
//! A process implements [`Handler`] to expose the methods it serves. The
//! transport calls into it for every inbound request/notification and ships
//! the reply back automatically.

use async_trait::async_trait;

use crate::error::RpcError;

/// Server-side dispatch for inbound traffic on a connection.
///
/// Implementations are shared across the connection's lifetime (`Send + Sync`)
/// and each call may run concurrently, so keep handlers cheap or offload work.
#[async_trait]
pub trait Handler: Send + Sync + 'static {
    /// Handle an inbound request and produce its result (or an error).
    ///
    /// The default rejects everything with `-32601 Method not found`.
    async fn on_request(
        &self,
        method: &str,
        _params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        Err(RpcError::method_not_found(method))
    }

    /// Handle an inbound notification. Notifications have no reply; the default
    /// ignores them.
    async fn on_notification(&self, _method: &str, _params: serde_json::Value) {}
}

/// A [`Handler`] that serves nothing — useful for a pure client peer.
pub struct NoopHandler;

#[async_trait]
impl Handler for NoopHandler {}
