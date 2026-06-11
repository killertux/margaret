//! `margaret-rpc` — a generic, domain-agnostic JSON-RPC 2.0 peer.
//!
//! This crate knows nothing about Margaret. It speaks JSON-RPC 2.0 over any
//! async byte stream using **newline-delimited JSON** framing (one message per
//! line), and exposes a symmetric [`Peer`]: each side can issue requests and
//! notifications and answer inbound traffic via a [`Handler`].
//!
//! ```no_run
//! # use margaret_rpc::{connect, NoopHandler};
//! # async fn demo(reader: tokio::io::DuplexStream, writer: tokio::io::DuplexStream) {
//! let (peer, driver) = connect(reader, writer, NoopHandler);
//! tokio::spawn(driver.run());
//! let _: serde_json::Value = peer.request("initialize", ()).await.unwrap();
//! # }
//! ```
//!
//! See `ARCHITECTURE.md` §5 for the transport design.

mod error;
pub mod frame;
mod handler;
mod message;

pub use error::{RpcError, codes};
pub use handler::{Handler, NoopHandler};

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::StreamExt;
use tokio_util::codec::{FramedRead, LinesCodec};

use message::{Frame, Incoming, JSONRPC_VERSION, Outgoing, OutgoingResponse};

/// In-flight outgoing requests awaiting their matching response, keyed by id.
type PendingMap = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<serde_json::Value, RpcError>>>>>;

/// A handle to one end of a JSON-RPC connection.
///
/// Cheap to [`clone`](Clone) — every clone shares the same connection. Issue
/// [`request`](Peer::request)s and [`notify`](Peer::notify) calls from any
/// clone, from any task. The connection is pumped by the [`ConnectionDriver`]
/// returned alongside the peer from [`connect`].
#[derive(Clone, Debug)]
pub struct Peer {
    outgoing: mpsc::Sender<String>,
    pending: PendingMap,
    next_id: Arc<AtomicI64>,
}

impl Peer {
    /// Send a request and await its typed result.
    ///
    /// Errors if the params/result fail to (de)serialize, the peer returns a
    /// JSON-RPC error, or the connection closes before a response arrives.
    pub async fn request<P, R>(&self, method: &str, params: P) -> Result<R, RpcError>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let params = serde_json::to_value(params)?;
        let line = serde_json::to_string(&Outgoing {
            jsonrpc: JSONRPC_VERSION,
            id: Some(id),
            method,
            params,
        })?;

        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending mutex poisoned")
            .insert(id, tx);

        if self.outgoing.send(line).await.is_err() {
            self.pending
                .lock()
                .expect("pending mutex poisoned")
                .remove(&id);
            return Err(RpcError::internal("connection closed"));
        }

        let value = rx
            .await
            .map_err(|_| RpcError::internal("connection closed before response"))??;
        serde_json::from_value(value).map_err(RpcError::from)
    }

    /// Send a notification (fire-and-forget; no response is expected).
    pub async fn notify<P>(&self, method: &str, params: P) -> Result<(), RpcError>
    where
        P: Serialize,
    {
        let params = serde_json::to_value(params)?;
        let line = serde_json::to_string(&Outgoing {
            jsonrpc: JSONRPC_VERSION,
            id: None,
            method,
            params,
        })?;
        self.outgoing
            .send(line)
            .await
            .map_err(|_| RpcError::internal("connection closed"))
    }
}

/// Establish a JSON-RPC peer over the given byte streams.
///
/// Returns the [`Peer`] handle and a [`ConnectionDriver`]; the connection does
/// nothing until you run the driver (typically `tokio::spawn(driver.run())`).
pub fn connect<R, W, H>(reader: R, writer: W, handler: H) -> (Peer, ConnectionDriver<R, W, H>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    H: Handler,
{
    // Bounded so a slow writer applies backpressure rather than buffering
    // unboundedly. The driver holds a sender clone, so the channel only closes
    // once the driver itself is dropped.
    let (out_tx, out_rx) = mpsc::channel::<String>(64);
    let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
    let peer = Peer {
        outgoing: out_tx.clone(),
        pending: pending.clone(),
        next_id: Arc::new(AtomicI64::new(1)),
    };
    let driver = ConnectionDriver {
        reader,
        writer,
        handler: Arc::new(handler),
        pending,
        out_tx,
        out_rx,
    };
    (peer, driver)
}

/// Pumps a single connection: reads inbound frames, dispatches them to the
/// [`Handler`], and writes outbound frames. Run it once with [`run`](Self::run);
/// it completes when the read side reaches EOF.
pub struct ConnectionDriver<R, W, H> {
    reader: R,
    writer: W,
    handler: Arc<H>,
    pending: PendingMap,
    out_tx: mpsc::Sender<String>,
    out_rx: mpsc::Receiver<String>,
}

impl<R, W, H> ConnectionDriver<R, W, H>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    H: Handler,
{
    /// Drive the connection until the peer closes its write side (EOF) or an
    /// I/O error occurs. Either way, in-flight requests are failed so their
    /// callers don't hang waiting for a response that will never arrive.
    pub async fn run(self) -> std::io::Result<()> {
        let ConnectionDriver {
            reader,
            mut writer,
            handler,
            pending,
            out_tx,
            mut out_rx,
        } = self;
        let mut frames = FramedRead::new(reader, LinesCodec::new());

        let outcome = loop {
            tokio::select! {
                inbound = frames.next() => match inbound {
                    Some(Ok(line)) => handle_inbound(&line, &handler, &pending, &out_tx).await,
                    Some(Err(err)) => {
                        break Err(std::io::Error::new(std::io::ErrorKind::InvalidData, err));
                    }
                    None => break Ok(()), // peer closed the connection
                },
                outbound = out_rx.recv() => {
                    // Unreachable `None`: `out_tx` above keeps the channel open.
                    if let Some(line) = outbound {
                        let write = async {
                            writer.write_all(line.as_bytes()).await?;
                            writer.write_all(b"\n").await?;
                            writer.flush().await
                        };
                        if let Err(err) = write.await {
                            break Err(err);
                        }
                    }
                }
            }
        };

        // The connection is gone: resolve every pending request with an error
        // so awaiting callers fail fast instead of hanging forever.
        for (_, tx) in pending.lock().expect("pending mutex poisoned").drain() {
            let _ = tx.send(Err(RpcError::internal("connection closed")));
        }

        outcome
    }
}

/// Classify one inbound line and route it.
///
/// Responses resolve their pending request synchronously. Notifications are
/// awaited **inline**, so they are delivered to the handler in wire order
/// (important for streamed sequences like message deltas). Requests are
/// **spawned**, so a slow request handler cannot stall the connection.
async fn handle_inbound<H: Handler>(
    line: &str,
    handler: &Arc<H>,
    pending: &PendingMap,
    out_tx: &mpsc::Sender<String>,
) {
    let Ok(incoming) = serde_json::from_str::<Incoming>(line) else {
        // Malformed frame with no recoverable id; nothing to respond to.
        return;
    };
    let Some(frame) = incoming.classify() else {
        return;
    };

    match frame {
        Frame::Response { id, outcome } => {
            if let Some(tx) = pending.lock().expect("pending mutex poisoned").remove(&id) {
                let _ = tx.send(outcome);
            }
        }
        Frame::Request { id, method, params } => {
            let handler = Arc::clone(handler);
            let out_tx = out_tx.clone();
            tokio::spawn(async move {
                let response = match handler.on_request(&method, params).await {
                    Ok(result) => OutgoingResponse::success(id, result),
                    Err(err) => OutgoingResponse::failure(id, err),
                };
                if let Ok(line) = serde_json::to_string(&response) {
                    let _ = out_tx.send(line).await;
                }
            });
        }
        Frame::Notification { method, params } => {
            handler.on_notification(&method, params).await;
        }
    }
}
