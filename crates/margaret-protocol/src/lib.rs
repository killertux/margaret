//! Margaret protocol — the shared contract between processes.
//!
//! This crate is **pure data**: method names, parameter/result structs, and
//! version constants, all `serde`-serializable. It contains no logic and no
//! transport code (that lives in `margaret-rpc`).
//!
//! See `ARCHITECTURE.md` §6 for the full message catalogue. For M0 only the
//! `initialize` handshake is defined.

use serde::{Deserialize, Serialize};

/// The protocol version both peers must agree on during [`initialize`].
///
/// Bump this whenever a wire-incompatible change is made. A peer that receives
/// a different version from its counterpart must refuse to proceed.
///
/// [`initialize`]: methods::INITIALIZE
pub const PROTOCOL_VERSION: &str = "0.1.0";

/// Verify a peer's advertised protocol version against this build's.
///
/// Both sides of every link call this during the handshake — the responder on
/// the inbound `initialize` params, the caller on the returned result — so a
/// version skew is rejected before any real traffic flows. Returns a
/// descriptive message on mismatch; callers map it to their own error type
/// (`RpcError` on the responder side, `anyhow` on the caller side).
pub fn check_protocol_version(peer_version: &str) -> Result<(), String> {
    if peer_version == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(format!(
            "protocol version mismatch: peer speaks {peer_version}, \
             this build speaks {PROTOCOL_VERSION}"
        ))
    }
}

/// JSON-RPC method names, kept as constants so callers never hand-type them.
pub mod methods {
    /// The handshake every link performs first: version + capability exchange.
    pub const INITIALIZE: &str = "initialize";

    /// Methods on the TUI ↔ agent link. See [`crate::session`].
    pub mod session {
        /// TUI → agent request: open a session for a workspace.
        pub const INITIALIZE: &str = "session/initialize";
        /// TUI → agent request: submit a user turn. Resolves at turn end.
        pub const PROMPT: &str = "session/prompt";
        /// TUI → agent notification: cancel the in-flight turn.
        pub const CANCEL: &str = "session/cancel";
        /// TUI → agent notification: rewind history to before a user message
        /// (the "retry from here" action).
        pub const REWIND: &str = "session/rewind";
        /// agent → TUI notification: a chunk of streamed assistant text.
        pub const MESSAGE_DELTA: &str = "session/messageDelta";
        /// agent → TUI notification: a chunk of streamed model *reasoning*.
        pub const REASONING_DELTA: &str = "session/reasoningDelta";
        /// agent → TUI notification: the agent is about to run a tool.
        pub const TOOL_CALL: &str = "session/toolCall";
        /// agent → TUI notification: a tool finished; carries its (previewed) output.
        pub const TOOL_RESULT: &str = "session/toolResult";
        /// agent → TUI notification: the current turn is complete.
        pub const TURN_COMPLETE: &str = "session/turnComplete";
        /// agent → TUI request: ask the human to approve a tool call.
        pub const REQUEST_APPROVAL: &str = "session/requestApproval";
        /// agent → TUI request: ask the human a question, await a typed/chosen answer.
        pub const REQUEST_INPUT: &str = "session/requestInput";
        /// TUI → agent notification: switch the session mode (plan / build).
        pub const SET_MODE: &str = "session/setMode";
        /// agent → TUI notification: the session mode changed (e.g. on approval).
        pub const MODE_CHANGED: &str = "session/modeChanged";
        /// agent → TUI request: present a plan for the human to approve or revise.
        pub const REQUEST_PLAN_REVIEW: &str = "session/requestPlanReview";
        /// agent → TUI notification: replace the transcript (on `/new` / `/resume`).
        pub const RESTORE: &str = "session/restore";
    }

    /// Methods on the agent ↔ tool-server link (MCP-shaped). See [`crate::tools`].
    pub mod tools {
        /// agent → tool server request: enumerate the tools this server offers.
        pub const LIST: &str = "tools/list";
        /// agent → tool server request: invoke a tool by name.
        pub const CALL: &str = "tools/call";
    }

    /// Methods on the agent ↔ llm link. See [`crate::llm`].
    pub mod llm {
        /// agent → llm request: run a chat completion (optionally with tools).
        pub const COMPLETE: &str = "llm/complete";
        /// llm → agent notification: a streamed token chunk for an in-flight
        /// completion, tagged with its `stream_id`.
        pub const DELTA: &str = "llm/delta";
        /// llm → agent notification: a streamed *reasoning* chunk for an
        /// in-flight completion, tagged with its `stream_id`. Reuses [`Delta`].
        pub const REASONING_DELTA: &str = "llm/reasoningDelta";
    }
}

/// Identifies one end of a connection (sent in both directions of the handshake).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    /// Human-readable component name, e.g. `"margaret-agent"`.
    pub name: String,
    /// Component version, typically its crate version.
    pub version: String,
}

/// Capabilities a peer advertises during the handshake.
///
/// Empty for M0; fields are added as features land so peers can negotiate
/// behaviour without a version bump.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {}

/// Params for [`methods::INITIALIZE`] — sent by the initiating peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeParams {
    /// The version the caller speaks; the callee compares against its own.
    pub protocol_version: String,
    /// Who is connecting.
    pub client_info: PeerInfo,
    /// What the caller supports.
    #[serde(default)]
    pub capabilities: Capabilities,
}

/// Result of [`methods::INITIALIZE`] — returned by the responding peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeResult {
    /// The version the callee speaks; the caller verifies it matches.
    pub protocol_version: String,
    /// Who answered.
    pub server_info: PeerInfo,
    /// What the callee supports.
    #[serde(default)]
    pub capabilities: Capabilities,
}

/// Messages on the TUI ↔ agent link (`session/*`).
///
/// See `ARCHITECTURE.md` §6.1. For M1 this is the minimal echo surface:
/// initialize, prompt, streamed deltas, and turn completion.
pub mod session {
    use super::PeerInfo;
    use super::tools::Risk;
    use serde::{Deserialize, Serialize};

    /// Params for `session/initialize` — the TUI opening a session.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct InitializeParams {
        /// Protocol version the TUI speaks.
        pub protocol_version: String,
        /// Who is connecting.
        pub client_info: PeerInfo,
        /// Absolute path to the workspace root the session operates on.
        pub workspace: String,
    }

    /// Result of `session/initialize`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct InitializeResult {
        /// Protocol version the agent speaks.
        pub protocol_version: String,
        /// Who answered.
        pub server_info: PeerInfo,
    }

    /// Params for `session/prompt` — one user turn.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct PromptParams {
        /// The user's message text.
        pub text: String,
    }

    /// Result of `session/prompt`, returned once the turn is complete.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct PromptResult {}

    /// Params for `session/rewind` — drop the user turn at `user_message_index`
    /// (0-based, counting only real prompts) and everything after it, so the
    /// user can edit and resubmit from there. Keeps the agent's history in step
    /// with the TUI transcript.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RewindParams {
        /// Index of the user turn to rewind to (0-based over real prompts).
        pub user_message_index: u32,
    }

    /// Payload of the `session/messageDelta` notification.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct MessageDelta {
        /// A chunk of assistant text to append to the current message.
        pub text: String,
    }

    /// Payload of the `session/reasoningDelta` notification: a chunk of the
    /// model's streamed reasoning (shown in its own block, before the answer).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ReasoningDelta {
        /// A chunk of reasoning text to append to the current reasoning block.
        pub text: String,
    }

    /// Payload of the `session/toolCall` notification: the agent is invoking a
    /// tool. Rendered as its own block, separate from assistant text.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ToolCall {
        /// Tool being invoked.
        pub tool: String,
        /// The model's JSON-encoded arguments.
        pub arguments: String,
    }

    /// Payload of the `session/toolResult` notification: a tool's (previewed)
    /// output, closing the matching `toolCall` block.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ToolResult {
        /// A short preview of the tool's output (or a denial reason).
        pub content: String,
        /// Whether the tool reported (or the call was denied as) an error.
        pub is_error: bool,
    }

    /// Payload of the `session/turnComplete` notification.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct TurnComplete {}

    /// Params for `session/requestApproval` — the agent asking before a tool call.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ApprovalRequest {
        /// Tool the agent wants to run.
        pub tool: String,
        /// Arguments (the model's JSON-encoded args).
        pub arguments: String,
        /// Risk class of the tool, for display and emphasis.
        pub risk: Risk,
    }

    /// Result of `session/requestApproval`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ApprovalResponse {
        /// Whether the human approved the call.
        pub approved: bool,
    }

    /// How the user answers a `session/requestInput` question.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum AskFormat {
        /// Free-form typed answer.
        #[default]
        Text,
        /// Yes / no.
        Confirm,
        /// Pick exactly one of `options`.
        Select,
        /// Pick any subset of `options`.
        Multiselect,
    }

    /// Params for `session/requestInput` — the agent asking the user a question.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct InputRequest {
        /// The question to put to the user.
        pub question: String,
        /// How the user answers it.
        pub format: AskFormat,
        /// Choices for `select`/`multiselect`; empty for `text`/`confirm`.
        #[serde(default)]
        pub options: Vec<String>,
    }

    /// Result of `session/requestInput`. `answer` is the typed text, the chosen
    /// option, "yes"/"no", or comma-joined choices; empty if the user dismissed.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct InputResponse {
        /// The user's answer (empty if they dismissed the question).
        pub answer: String,
    }

    /// The session mode. In `Plan`, the agent investigates with read-only tools
    /// and proposes a plan; in `Build` (the default) it implements.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum Mode {
        /// Investigate and propose a plan; mutating tools are gated off.
        Plan,
        /// Implement, gated only by the approval policy.
        #[default]
        Build,
    }

    impl Mode {
        /// Parse a mode name (case-insensitive), e.g. from a `/plan` command.
        pub fn parse(s: &str) -> Option<Self> {
            match s.trim().to_ascii_lowercase().as_str() {
                "plan" => Some(Self::Plan),
                "build" => Some(Self::Build),
                _ => None,
            }
        }

        /// The canonical lowercase name (matches the TOML/protocol representation).
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Plan => "plan",
                Self::Build => "build",
            }
        }
    }

    /// Params for `session/setMode` (TUI → agent) and `session/modeChanged`
    /// (agent → TUI): the session mode to switch to / that was switched to.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ModeParams {
        /// The mode now in effect.
        pub mode: Mode,
    }

    /// Params for `session/requestPlanReview` — the agent presenting a plan.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct PlanReviewRequest {
        /// The proposed plan (Markdown).
        pub plan: String,
    }

    /// Result of `session/requestPlanReview`. When `approved`, the agent saves
    /// the plan and builds; otherwise `feedback` (possibly empty) steers a revision.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct PlanReviewResponse {
        /// Whether the human approved the plan.
        pub approved: bool,
        /// Requested changes when not approved (empty to just keep planning).
        #[serde(default)]
        pub feedback: String,
    }

    /// One rebuilt transcript block, derived from a resumed session's messages
    /// so the TUI can repaint without replaying the whole conversation.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum TranscriptEntry {
        /// A user prompt.
        User(String),
        /// A run of assistant text.
        Assistant(String),
        /// A tool call and its (full) result.
        Tool {
            tool: String,
            arguments: String,
            result: String,
            is_error: bool,
        },
        /// A plan the agent presented (from a `present_plan` call).
        Plan(String),
    }

    /// Params for `session/restore`: the transcript to display (empty clears it).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RestoreParams {
        /// The transcript blocks, oldest first.
        pub entries: Vec<TranscriptEntry>,
    }
}

/// Messages on the agent ↔ tool-server link (`tools/*`).
///
/// See `ARCHITECTURE.md` §6.3 and §8. A tool server advertises its tools via
/// `tools/list` and runs them via `tools/call`. Tool *failures* are normal
/// results with `is_error: true` (the model can read and react to them), not
/// transport errors.
pub mod tools {
    use serde::{Deserialize, Serialize};

    /// How dangerous a tool is, driving the agent's approval policy (§8).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Risk {
        /// Observes only; safe to auto-approve (e.g. `read_file`, `list_dir`).
        ReadOnly,
        /// Changes workspace state (e.g. `write_file`, `edit_file`).
        Mutating,
        /// Arbitrary side effects (e.g. `run_bash`).
        Dangerous,
    }

    /// One tool's manifest entry, returned by `tools/list`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ToolSpec {
        /// Unique tool name, e.g. `read_file`.
        pub name: String,
        /// One-line description shown to the model.
        pub description: String,
        /// JSON Schema for the tool's arguments (generated from a Rust struct).
        pub input_schema: serde_json::Value,
        /// Risk class for the approval policy.
        pub risk: Risk,
    }

    /// Result of `tools/list`.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ListResult {
        /// Every tool this server offers.
        pub tools: Vec<ToolSpec>,
    }

    /// Params for `tools/call`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct CallParams {
        /// Which tool to invoke.
        pub name: String,
        /// Arguments, matching the tool's `input_schema`.
        pub arguments: serde_json::Value,
    }

    /// Result of `tools/call`. `is_error` distinguishes a tool that ran and
    /// failed (still a successful RPC) from a tool that succeeded.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct CallResult {
        /// Textual output (or error message when `is_error`).
        pub content: String,
        /// True if the tool reported a failure.
        pub is_error: bool,
    }
}

/// Messages on the agent ↔ llm link (`llm/*`).
///
/// See `ARCHITECTURE.md` §6.2 and §9. Provider-neutral chat types: the agent
/// speaks these, and `margaret-llm` translates them to the `llm` crate. When a
/// `stream_id` is set, the provider streams token chunks as [`llm::Delta`]
/// notifications and resolves `llm/complete` with the assembled message.
pub mod llm {
    use serde::{Deserialize, Serialize};

    /// Who authored a chat message.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Role {
        /// System / instruction prompt.
        System,
        /// The end user.
        User,
        /// The model.
        Assistant,
        /// A tool result being fed back to the model.
        Tool,
    }

    /// A tool invocation requested by the model (or replayed in history).
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ToolCall {
        /// Provider-assigned id, used to correlate the result.
        pub id: String,
        /// Tool name to invoke.
        pub name: String,
        /// Arguments as a JSON-encoded string (the provider's own encoding).
        pub arguments: String,
    }

    /// One chat message in the conversation.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Message {
        /// Author of the message.
        pub role: Role,
        /// Text content (may be empty for a pure tool-call turn).
        #[serde(default)]
        pub content: String,
        /// Tool calls requested by an assistant turn.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub tool_calls: Vec<ToolCall>,
        /// For a `Tool` message: the id of the call this result answers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tool_call_id: Option<String>,
    }

    /// A tool the model may call, as advertised to the provider.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ToolDef {
        /// Tool name.
        pub name: String,
        /// One-line description.
        pub description: String,
        /// JSON Schema for the tool's arguments.
        pub input_schema: serde_json::Value,
    }

    /// Params for `llm/complete`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct CompleteParams {
        /// Provider model slug (e.g. an OpenRouter model id).
        pub model: String,
        /// Full conversation so far.
        pub messages: Vec<Message>,
        /// Tools the model may call this turn.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub tools: Vec<ToolDef>,
        /// If set, the provider streams token chunks as [`Delta`] notifications
        /// tagged with this id while the request is in flight.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stream_id: Option<u64>,
    }

    /// Payload of the `llm/delta` notification: one streamed text chunk.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Delta {
        /// Correlates this chunk with its `llm/complete` request.
        pub stream_id: u64,
        /// The incremental assistant text.
        pub text: String,
    }

    /// Token accounting reported by the provider.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Usage {
        /// Tokens in the prompt.
        pub prompt_tokens: u32,
        /// Tokens in the completion.
        pub completion_tokens: u32,
        /// Sum of prompt + completion.
        pub total_tokens: u32,
    }

    /// Result of `llm/complete`: the assistant's reply for this turn.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct CompleteResult {
        /// Assistant text (may be empty when the model only calls tools).
        #[serde(default)]
        pub content: String,
        /// Tool calls the model wants run before continuing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub tool_calls: Vec<ToolCall>,
        /// Token usage, if the provider reported it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub usage: Option<Usage>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_params_round_trip() {
        let params = InitializeParams {
            protocol_version: PROTOCOL_VERSION.to_string(),
            client_info: PeerInfo {
                name: "margaret-tui".to_string(),
                version: "0.1.0".to_string(),
            },
            capabilities: Capabilities::default(),
        };
        let json = serde_json::to_string(&params).unwrap();
        let back: InitializeParams = serde_json::from_str(&json).unwrap();
        assert_eq!(params, back);
    }

    #[test]
    fn initialize_result_round_trip() {
        let result = InitializeResult {
            protocol_version: PROTOCOL_VERSION.to_string(),
            server_info: PeerInfo {
                name: "margaret-agent".to_string(),
                version: "0.1.0".to_string(),
            },
            capabilities: Capabilities::default(),
        };
        let json = serde_json::to_string(&result).unwrap();
        let back: InitializeResult = serde_json::from_str(&json).unwrap();
        assert_eq!(result, back);
    }

    #[test]
    fn version_check_accepts_self_and_rejects_skew() {
        assert!(check_protocol_version(PROTOCOL_VERSION).is_ok());
        assert!(check_protocol_version("0.0.0").is_err());
    }

    #[test]
    fn mode_parses_and_defaults_to_build() {
        use session::Mode;
        assert_eq!(Mode::parse("Plan"), Some(Mode::Plan));
        assert_eq!(Mode::parse(" build "), Some(Mode::Build));
        assert_eq!(Mode::parse("act"), None);
        assert_eq!(Mode::default(), Mode::Build);
        assert_eq!(Mode::Plan.as_str(), "plan");
        // Round-trips through the wire representation.
        let json = serde_json::to_string(&session::ModeParams { mode: Mode::Plan }).unwrap();
        assert_eq!(json, r#"{"mode":"plan"}"#);
    }
}
