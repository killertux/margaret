//! `margaret-llm-mock` — a scripted stand-in for `margaret-llm`.
//!
//! Speaks the same `initialize` / `llm/complete` protocol, but instead of
//! calling a real model it replays canned responses, so the agent loop can be
//! tested end-to-end with no network and no API key. The agent points at it via
//! `MARGARET_LLM_BIN`.
//!
//! Behaviour (env-driven):
//! - `MOCK_LLM_DELAY_MS=<n>` — sleep `n` ms, then return a final reply. Used to
//!   test cancellation (the agent should abort before this resolves).
//! - `MOCK_LLM_TOOL` / `MOCK_LLM_TOOL_ARGS` — which tool the first completion
//!   requests (default `list_dir` of `.`).
//! - `MOCK_LLM_REASONING=1` — stream a line of reasoning as `llm/reasoningDelta`
//!   before the answer (exercises the reasoning-block pipeline).
//! - `MOCK_LLM_STREAM=1` — the final answer is **streamed** as `llm/delta`
//!   notifications, and the `llm/complete` result carries *empty* content. So
//!   the text reaches the TUI only via the streaming path — proving it works
//!   (a regression there can't be masked by the agent's non-streaming fallback).
//! - otherwise — the final answer is returned in the `llm/complete` result.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use margaret_protocol::{
    InitializeResult, PROTOCOL_VERSION, PeerInfo,
    llm::{CompleteParams, CompleteResult, Delta, Role, ToolCall},
    methods,
};
use margaret_rpc::{Handler, Peer, RpcError, connect};

const FINAL_ANSWER: &str = "TASK COMPLETE";
const REASONING: &str = "Thinking about the request.";

struct MockHandler {
    peer: Arc<OnceLock<Peer>>,
}

impl MockHandler {
    async fn complete(&self, params: CompleteParams) -> CompleteResult {
        // Echo the advertised tool names back as the answer, so a test can assert
        // which tools the agent offered (e.g. that plan mode drops write tools).
        if std::env::var("MOCK_LLM_ECHO_TOOLS").is_ok() {
            let names: Vec<&str> = params.tools.iter().map(|t| t.name.as_str()).collect();
            return CompleteResult {
                content: format!("tools: {}", names.join(", ")),
                tool_calls: vec![],
                usage: None,
            };
        }

        if let Some(ms) = std::env::var("MOCK_LLM_DELAY_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            return CompleteResult {
                content: "delayed reply".to_string(),
                tool_calls: vec![],
                usage: None,
            };
        }

        let has_tool_result = params.messages.iter().any(|m| m.role == Role::Tool);
        if !has_tool_result {
            // First step: request a tool. Configurable so tests can pick a tool
            // of a given risk class (e.g. `write_file` to trigger approval).
            let name = std::env::var("MOCK_LLM_TOOL").unwrap_or_else(|_| "list_dir".to_string());
            let arguments = std::env::var("MOCK_LLM_TOOL_ARGS")
                .unwrap_or_else(|_| r#"{"path":"."}"#.to_string());
            return CompleteResult {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".to_string(),
                    name,
                    arguments,
                }],
                usage: None,
            };
        }

        // Optionally request a *second* tool after the first result, so tests
        // can script "do A, then do B" (e.g. read a file, then run a skill that
        // the read just made discoverable).
        let tool_results = params
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .count();
        if tool_results == 1
            && let Ok(name) = std::env::var("MOCK_LLM_TOOL2")
        {
            let arguments =
                std::env::var("MOCK_LLM_TOOL2_ARGS").unwrap_or_else(|_| "{}".to_string());
            return CompleteResult {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_2".to_string(),
                    name,
                    arguments,
                }],
                usage: None,
            };
        }

        // After a tool ran, optionally echo the system context back as the
        // answer, so tests can assert which AGENTS.md / guidance reached us.
        if std::env::var("MOCK_LLM_ECHO_SYSTEM").is_ok() {
            let system: String = params
                .messages
                .iter()
                .filter(|m| m.role == Role::System)
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            return CompleteResult {
                content: system,
                tool_calls: vec![],
                usage: None,
            };
        }

        // Optionally stream reasoning first — it lands in its own TUI block,
        // ahead of the answer.
        if std::env::var("MOCK_LLM_REASONING").is_ok()
            && let Some(stream_id) = params.stream_id
        {
            let peer = self.peer.get().expect("peer set before handling");
            for chunk in REASONING.split_inclusive(' ') {
                let _ = peer
                    .notify(
                        methods::llm::REASONING_DELTA,
                        Delta {
                            stream_id,
                            text: chunk.to_string(),
                        },
                    )
                    .await;
            }
        }

        // Final step: stream the answer, or return it whole.
        match params
            .stream_id
            .filter(|_| std::env::var("MOCK_LLM_STREAM").is_ok())
        {
            Some(stream_id) => {
                let peer = self.peer.get().expect("peer set before handling");
                for chunk in FINAL_ANSWER.split_inclusive(' ') {
                    let _ = peer
                        .notify(
                            methods::llm::DELTA,
                            Delta {
                                stream_id,
                                text: chunk.to_string(),
                            },
                        )
                        .await;
                }
                // Empty content: the text reached the TUI only via deltas.
                CompleteResult {
                    content: String::new(),
                    tool_calls: vec![],
                    usage: None,
                }
            }
            None => CompleteResult {
                content: FINAL_ANSWER.to_string(),
                tool_calls: vec![],
                usage: None,
            },
        }
    }
}

#[async_trait]
impl Handler for MockHandler {
    async fn on_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        match method {
            methods::INITIALIZE => {
                let result = InitializeResult {
                    protocol_version: PROTOCOL_VERSION.to_string(),
                    server_info: PeerInfo {
                        name: "margaret-llm-mock".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                    },
                    capabilities: Default::default(),
                };
                Ok(serde_json::to_value(result)?)
            }
            methods::llm::COMPLETE => {
                let params: CompleteParams = serde_json::from_value(params)?;
                let result = self.complete(params).await;
                Ok(serde_json::to_value(result)?)
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let peer_cell = Arc::new(OnceLock::new());
    let handler = MockHandler {
        peer: Arc::clone(&peer_cell),
    };
    let (peer, driver) = connect(tokio::io::stdin(), tokio::io::stdout(), handler);
    peer_cell.set(peer).expect("peer cell set exactly once");
    driver.run().await?;
    Ok(())
}
