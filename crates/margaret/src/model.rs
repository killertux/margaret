//! The **Model**: all UI state, as pure data.
//!
//! The model is owned solely by the runtime loop and mutated only by
//! [`update`](crate::update::update). Nothing here performs IO.

use margaret_protocol::session::{AskFormat, Mode};
use ratatui_textarea::TextArea;

use crate::theme::Theme;

/// Cap on retained log lines (a ring buffer for the log pane).
pub const MAX_LOG_LINES: usize = 1000;

/// One block in the transcript. Each variant renders as its own visually
/// separated block (see [`view`](crate::view)), so assistant text and tool
/// activity never run together in one run of text.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Entry {
    /// A user prompt.
    User(String),
    /// A run of assistant text. A new one starts after any tool block, so
    /// pre-tool and post-tool prose stay in separate blocks.
    Assistant(String),
    /// A run of streamed model reasoning, shown dimmed before the answer.
    Reasoning(String),
    /// A tool invocation and its (previewed) result, shown as a gray block.
    Tool {
        tool: String,
        arguments: String,
        /// `None` until the matching `toolResult` arrives.
        result: Option<String>,
        is_error: bool,
    },
    /// A plan the agent presented for review (`session/requestPlanReview`),
    /// rendered as Markdown in its own block.
    Plan(String),
}

/// A pending tool-approval request awaiting the user's y/n decision.
///
/// Carries the inbound request's id; the decision is delivered by writing a
/// response frame for it via [`Command::Respond`](crate::message::Command::Respond).
pub struct ApprovalPrompt {
    pub tool: String,
    pub arguments: String,
    pub risk: String,
    pub request_id: i64,
}

/// A pending question from the agent (`session/requestInput`) awaiting the
/// user's answer. Carries the live selection state and the inbound request id;
/// the answer is delivered via
/// [`Command::RespondInput`](crate::message::Command::RespondInput).
pub struct InputPrompt {
    pub question: String,
    pub format: AskFormat,
    /// Choices for `select`/`multiselect`; empty otherwise.
    pub options: Vec<String>,
    pub request_id: i64,
    /// Highlighted option (`select`/`multiselect`).
    pub cursor: usize,
    /// Per-option toggle state (`multiselect`).
    pub chosen: Vec<bool>,
}

/// A pending plan review (`session/requestPlanReview`) awaiting the user's
/// decision. The decision is delivered via
/// [`Command::RespondPlan`](crate::message::Command::RespondPlan).
pub struct PlanPrompt {
    pub request_id: i64,
}

/// The whole UI state.
#[derive(Default)]
pub struct Model {
    pub transcript: Vec<Entry>,
    /// The prompt editor — a multiline [`TextArea`] that handles cursor movement,
    /// word ops, Home/End, etc. Also reused as the text buffer for the `ask`
    /// text-format question and plan-review change requests. Built/cleared via
    /// [`fresh_input`](crate::update::fresh_input) so it stays themed.
    pub input: TextArea<'static>,
    /// True while a turn is in flight (input is disabled).
    pub working: bool,
    /// Current session mode (plan / build); drives the input-box banner.
    pub mode: Mode,
    /// Set when the agent is asking the user to approve a tool call.
    pub approval: Option<ApprovalPrompt>,
    /// Set when the agent is asking the user a question (`ask` tool).
    pub question: Option<InputPrompt>,
    /// Set when the agent presented a plan awaiting approve / request-changes.
    pub plan_review: Option<PlanPrompt>,
    /// True while typing a change request for the pending plan (input is the
    /// feedback buffer rather than a new prompt).
    pub plan_feedback: bool,
    /// Transcript index of the user message highlighted for retry (Shift+↑/↓).
    /// `None` when not selecting. Always points at a real-prompt `User` entry.
    pub selected: Option<usize>,
    /// Captured agent/tool/llm stderr lines (ring buffer for the log pane).
    pub logs: Vec<String>,
    /// Whether the log pane is visible (toggled with Ctrl+L).
    pub show_logs: bool,
    /// Lines scrolled up from the bottom of the transcript. `0` follows the
    /// latest (auto-scroll); scrolling up increases it. The runtime clamps it to
    /// the content height each frame, and the view turns it into a render offset.
    pub scroll: u16,
    /// Active colour theme (set from config at startup, changed via `/theme`).
    pub theme: Theme,
    /// Set to tear the loop down.
    pub should_quit: bool,
}
