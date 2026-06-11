//! LLM-provider supervision.
//!
//! Spawns the `margaret-llm` process and exposes `llm/complete`. The provider
//! inherits the agent's environment (including `OPENROUTER_API_KEY`).
//!
//! Streaming: each completion gets a `stream_id`; the provider emits `llm/delta`
//! notifications tagged with it, which [`DeltaHandler`] routes to the caller's
//! sink. A [`StreamGuard`] deregisters the sink when the call ends (or is
//! dropped on cancellation), so no entry leaks.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use async_trait::async_trait;
use margaret_protocol::{
    InitializeParams, InitializeResult, PROTOCOL_VERSION, PeerInfo,
    llm::{CompleteParams, CompleteResult, Delta},
    methods,
};
use margaret_rpc::{Handler, Peer, RpcError, connect};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

use crate::tools::sibling_binary;

/// A streamed chunk from the provider: either answer text or model reasoning.
pub enum Chunk {
    /// Assistant answer text (`llm/delta`).
    Text(String),
    /// Model reasoning (`llm/reasoningDelta`).
    Reasoning(String),
}

/// Per-stream delta sinks, keyed by `stream_id`.
type Streams = Arc<Mutex<HashMap<u64, UnboundedSender<Chunk>>>>;

/// Resolve the LLM provider binary. `MARGARET_LLM_BIN` overrides the default
/// sibling `margaret-llm` (used by tests to inject a mock provider).
fn llm_binary() -> PathBuf {
    std::env::var_os("MARGARET_LLM_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| sibling_binary("margaret-llm"))
}

/// Routes inbound `llm/delta` and `llm/reasoningDelta` notifications to the
/// matching stream's sink, tagged by kind.
struct DeltaHandler {
    streams: Streams,
}

impl DeltaHandler {
    fn route(&self, params: serde_json::Value, wrap: fn(String) -> Chunk) {
        if let Ok(delta) = serde_json::from_value::<Delta>(params)
            && let Some(sink) = self.streams.lock().unwrap().get(&delta.stream_id)
        {
            let _ = sink.send(wrap(delta.text));
        }
    }
}

#[async_trait]
impl Handler for DeltaHandler {
    async fn on_notification(&self, method: &str, params: serde_json::Value) {
        match method {
            methods::llm::DELTA => self.route(params, Chunk::Text),
            methods::llm::REASONING_DELTA => self.route(params, Chunk::Reasoning),
            _ => {}
        }
    }
}

/// Deregisters a stream's sink on drop — including when the `complete` future
/// is dropped on cancellation.
struct StreamGuard<'a> {
    streams: &'a Streams,
    id: u64,
}

impl Drop for StreamGuard<'_> {
    fn drop(&mut self) {
        self.streams.lock().unwrap().remove(&self.id);
    }
}

/// A handle to the running `margaret-llm` process.
pub struct LlmClient {
    peer: Peer,
    streams: Streams,
    next_id: AtomicU64,
}

impl LlmClient {
    /// Spawn `margaret-llm`, handshake, and return a client.
    ///
    /// If `api_key` is set (from config), it is injected into the child's
    /// environment as `OPENROUTER_API_KEY`; otherwise the child inherits the
    /// agent's environment unchanged.
    pub async fn launch(
        api_key: Option<String>,
        provider: margaret_config::Provider,
    ) -> anyhow::Result<Self> {
        let mut command = Command::new(llm_binary());
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            // The provider backend is non-secret config; inject it like the key
            // so margaret-llm stays a pure env consumer.
            .env(margaret_config::PROVIDER_ENV, provider.as_str());
        if let Some(key) = api_key {
            command.env(margaret_config::API_KEY_ENV, key);
        }
        let mut child = command.spawn().context("spawning margaret-llm")?;

        let stdout = child.stdout.take().context("llm has no stdout")?;
        let stdin = child.stdin.take().context("llm has no stdin")?;

        let streams: Streams = Arc::new(Mutex::new(HashMap::new()));
        let (peer, driver) = connect(
            stdout,
            stdin,
            DeltaHandler {
                streams: Arc::clone(&streams),
            },
        );
        tokio::spawn(driver.run());
        tokio::spawn(async move {
            let _ = child.wait().await;
        });

        let init: InitializeResult = peer
            .request(
                methods::INITIALIZE,
                InitializeParams {
                    protocol_version: PROTOCOL_VERSION.to_string(),
                    client_info: PeerInfo {
                        name: "margaret-agent".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                    },
                    capabilities: Default::default(),
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("llm initialize failed: {e}"))?;
        margaret_protocol::check_protocol_version(&init.protocol_version)
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        Ok(Self {
            peer,
            streams,
            next_id: AtomicU64::new(1),
        })
    }

    /// Run one chat completion, streaming text and reasoning chunks into `sink`.
    ///
    /// The sink is dropped (closed) when this returns or is cancelled, so the
    /// caller's forwarder can detect end-of-stream.
    pub async fn complete(
        &self,
        mut params: CompleteParams,
        sink: UnboundedSender<Chunk>,
    ) -> anyhow::Result<CompleteResult> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        params.stream_id = Some(id);
        self.streams.lock().unwrap().insert(id, sink);
        let _guard = StreamGuard {
            streams: &self.streams,
            id,
        };

        self.request(params).await
    }

    async fn request(&self, params: CompleteParams) -> anyhow::Result<CompleteResult> {
        self.peer
            .request::<_, CompleteResult>(methods::llm::COMPLETE, params)
            .await
            .map_err(|e: RpcError| anyhow::anyhow!("llm/complete failed: {e}"))
    }
}
