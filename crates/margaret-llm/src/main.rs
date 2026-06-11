//! `margaret-llm` — the LLM provider process.
//!
//! Wraps the [`llm`] crate targeting **OpenRouter** and exposes `llm/complete`
//! (see `ARCHITECTURE.md` §9). It is the only process that reads the API key and
//! touches the network.
//!
//! When the request carries a `stream_id`, the completion is **streamed**: each
//! text chunk is emitted as an `llm/delta` notification tagged with that id, and
//! the request resolves with the fully assembled message (text + tool calls).
//! Without a `stream_id` it falls back to a single non-streaming call.
//!
//! JSON-RPC peer over stdin/stdout; logs go to stderr.

mod convert;
mod openrouter;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use llm::builder::{LLMBackend, LLMBuilder};
use llm::chat::StreamChunk;
use margaret_config::Provider;
use margaret_protocol::{
    InitializeParams, InitializeResult, PROTOCOL_VERSION, PeerInfo,
    llm::{CompleteParams, CompleteResult, Delta, ToolCall, Usage},
    methods,
};
use margaret_rpc::{Handler, Peer, RpcError, connect};
use tokio_stream::StreamExt;

/// Environment variable holding the OpenRouter API key.
const API_KEY_ENV: &str = "OPENROUTER_API_KEY";

/// Serves `initialize` and `llm/complete`.
struct LlmHandler {
    /// Our own peer, for emitting `llm/delta` / `llm/reasoningDelta`. Set just
    /// after [`connect`].
    peer: Arc<OnceLock<Peer>>,
    /// Which provider backend to use (from `MARGARET_LLM_PROVIDER`).
    provider: Provider,
}

impl LlmHandler {
    fn peer(&self) -> &Peer {
        self.peer.get().expect("peer initialized before handling")
    }

    /// Dispatch a completion to the configured backend. Both backends stream
    /// `llm/delta` (and the OpenRouter SDK also `llm/reasoningDelta`) and resolve
    /// with the assembled `{ content, tool_calls, usage }`.
    async fn complete(&self, params: CompleteParams) -> Result<CompleteResult, RpcError> {
        let api_key = std::env::var(API_KEY_ENV)
            .map_err(|_| RpcError::internal(format!("{API_KEY_ENV} is not set")))?;

        match self.provider {
            Provider::OpenRouter => openrouter::complete(self.peer(), api_key, params).await,
            Provider::Llm => self.complete_via_llm(api_key, params).await,
        }
    }

    /// The generic `llm`-crate backend (OpenRouter). No streamed reasoning.
    async fn complete_via_llm(
        &self,
        api_key: String,
        params: CompleteParams,
    ) -> Result<CompleteResult, RpcError> {
        let (system, messages) = convert::to_chat(&params.messages);
        let tools = convert::to_tools(&params.tools);
        let tools_opt = (!tools.is_empty()).then_some(tools.as_slice());

        let mut builder = LLMBuilder::new()
            .backend(LLMBackend::OpenRouter)
            .api_key(api_key)
            .model(params.model);
        if let Some(system) = system {
            builder = builder.system(system);
        }
        let provider = builder
            .build()
            .map_err(|e| RpcError::internal(format!("building provider: {e}")))?;

        match params.stream_id {
            Some(stream_id) => {
                self.stream(&*provider, &messages, tools_opt, stream_id)
                    .await
            }
            None => Self::oneshot(&*provider, &messages, tools_opt).await,
        }
    }

    /// Stream the completion, emitting `llm/delta` per text chunk.
    async fn stream(
        &self,
        provider: &dyn llm::LLMProvider,
        messages: &[llm::chat::ChatMessage],
        tools: Option<&[llm::chat::Tool]>,
        stream_id: u64,
    ) -> Result<CompleteResult, RpcError> {
        let mut chunks = provider
            .chat_stream_with_tools(messages, tools)
            .await
            .map_err(|e| RpcError::internal(format!("stream failed: {e}")))?;

        let peer = self.peer.get().expect("peer initialized before handling");
        let mut content = String::new();
        let mut tool_calls = Vec::new();

        while let Some(chunk) = chunks.next().await {
            match chunk.map_err(|e| RpcError::internal(format!("stream error: {e}")))? {
                StreamChunk::Text(text) => {
                    content.push_str(&text);
                    let _ = peer
                        .notify(methods::llm::DELTA, Delta { stream_id, text })
                        .await;
                }
                StreamChunk::ToolUseComplete { tool_call, .. } => {
                    tool_calls.push(ToolCall {
                        id: tool_call.id,
                        name: tool_call.function.name,
                        arguments: tool_call.function.arguments,
                    });
                }
                StreamChunk::Done { .. } => break,
                // Start / partial-input chunks are folded into ToolUseComplete.
                StreamChunk::ToolUseStart { .. } | StreamChunk::ToolUseInputDelta { .. } => {}
            }
        }

        Ok(CompleteResult {
            content,
            tool_calls,
            usage: None,
        })
    }

    /// Non-streaming fallback: one call, full result (with token usage).
    async fn oneshot(
        provider: &dyn llm::LLMProvider,
        messages: &[llm::chat::ChatMessage],
        tools: Option<&[llm::chat::Tool]>,
    ) -> Result<CompleteResult, RpcError> {
        let response = match tools {
            Some(tools) => provider.chat_with_tools(messages, Some(tools)).await,
            None => provider.chat(messages).await,
        }
        .map_err(|e| RpcError::internal(format!("completion failed: {e}")))?;

        let tool_calls = response
            .tool_calls()
            .unwrap_or_default()
            .into_iter()
            .map(|tc| ToolCall {
                id: tc.id,
                name: tc.function.name,
                arguments: tc.function.arguments,
            })
            .collect();
        let usage = response.usage().map(|u| Usage {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            total_tokens: u.total_tokens,
        });

        Ok(CompleteResult {
            content: response.text().unwrap_or_default(),
            tool_calls,
            usage,
        })
    }
}

#[async_trait]
impl Handler for LlmHandler {
    async fn on_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        match method {
            methods::INITIALIZE => {
                let params: InitializeParams = serde_json::from_value(params)?;
                margaret_protocol::check_protocol_version(&params.protocol_version)
                    .map_err(RpcError::invalid_params)?;
                let result = InitializeResult {
                    protocol_version: PROTOCOL_VERSION.to_string(),
                    server_info: PeerInfo {
                        name: "margaret-llm".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                    },
                    capabilities: Default::default(),
                };
                Ok(serde_json::to_value(result)?)
            }
            methods::llm::COMPLETE => {
                let params: CompleteParams = serde_json::from_value(params)?;
                tracing::info!(model = %params.model, tools = params.tools.len(), "completion");
                let result = self.complete(params).await?;
                Ok(serde_json::to_value(result)?)
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let provider = std::env::var(margaret_config::PROVIDER_ENV)
        .ok()
        .and_then(|p| Provider::parse(&p))
        .unwrap_or_default();
    tracing::info!(provider = provider.as_str(), "margaret-llm starting");

    let peer_cell = Arc::new(OnceLock::new());
    let handler = LlmHandler {
        peer: Arc::clone(&peer_cell),
        provider,
    };
    let (peer, driver) = connect(tokio::io::stdin(), tokio::io::stdout(), handler);
    peer_cell.set(peer).expect("peer cell set exactly once");

    driver.run().await?;
    tracing::info!("margaret-llm shutting down");
    Ok(())
}
