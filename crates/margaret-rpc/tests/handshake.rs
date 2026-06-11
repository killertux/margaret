//! M0 end-to-end test: a real `initialize` handshake between two peers wired
//! together over an in-memory duplex pipe — the same shape the TUI ↔ agent link
//! will use over real process pipes, minus the OS.

use async_trait::async_trait;
use margaret_protocol::{
    Capabilities, InitializeParams, InitializeResult, PROTOCOL_VERSION, PeerInfo, methods,
};
use margaret_rpc::{Handler, NoopHandler, RpcError, connect};

/// Stands in for the agent: answers `initialize`, rejects everything else.
struct AgentHandler;

#[async_trait]
impl Handler for AgentHandler {
    async fn on_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        if method != methods::INITIALIZE {
            return Err(RpcError::method_not_found(method));
        }
        let params: InitializeParams = serde_json::from_value(params)?;
        if params.protocol_version != PROTOCOL_VERSION {
            return Err(RpcError::invalid_params(format!(
                "protocol version mismatch: peer speaks {}, we speak {PROTOCOL_VERSION}",
                params.protocol_version
            )));
        }
        let result = InitializeResult {
            protocol_version: PROTOCOL_VERSION.to_string(),
            server_info: PeerInfo {
                name: "margaret-agent".to_string(),
                version: "0.1.0".to_string(),
            },
            capabilities: Capabilities::default(),
        };
        Ok(serde_json::to_value(result)?)
    }
}

/// Wire a client peer and a server peer together over `tokio::io::duplex`.
fn wire(handler: AgentHandler) -> margaret_rpc::Peer {
    let (client_io, server_io) = tokio::io::duplex(8 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);

    let (_server_peer, server_driver) = connect(server_read, server_write, handler);
    tokio::spawn(server_driver.run());

    let (client_peer, client_driver) = connect(client_read, client_write, NoopHandler);
    tokio::spawn(client_driver.run());

    client_peer
}

#[tokio::test]
async fn initialize_handshake_round_trip() {
    let client = wire(AgentHandler);

    let params = InitializeParams {
        protocol_version: PROTOCOL_VERSION.to_string(),
        client_info: PeerInfo {
            name: "margaret-tui".to_string(),
            version: "0.1.0".to_string(),
        },
        capabilities: Capabilities::default(),
    };

    let result: InitializeResult = client
        .request(methods::INITIALIZE, params)
        .await
        .expect("handshake should succeed");

    assert_eq!(result.protocol_version, PROTOCOL_VERSION);
    assert_eq!(result.server_info.name, "margaret-agent");
}

#[tokio::test]
async fn unknown_method_yields_method_not_found() {
    let client = wire(AgentHandler);

    let err = client
        .request::<_, serde_json::Value>("does/not/exist", ())
        .await
        .expect_err("unknown method should error");

    assert_eq!(err.code, margaret_rpc::codes::METHOD_NOT_FOUND);
}

#[tokio::test]
async fn request_fails_fast_when_connection_closes() {
    // A request must not hang when the peer disconnects — it should resolve with
    // an error so the caller can react (e.g. the agent restarting a dead tool).
    let (client_io, server_io) = tokio::io::duplex(1024);
    let (client_read, client_write) = tokio::io::split(client_io);

    let (peer, driver) = connect(client_read, client_write, NoopHandler);
    let driver = tokio::spawn(driver.run());

    // Close the server end: the client now sees EOF.
    drop(server_io);

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        peer.request::<_, serde_json::Value>("any/method", ()),
    )
    .await;

    assert!(result.is_ok(), "request hung after the connection closed");
    assert!(
        result.unwrap().is_err(),
        "request should error when the connection is gone"
    );
    let _ = driver.await;
}
