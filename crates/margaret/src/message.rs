//! **Messages** (`Msg`) and **Commands**.
//!
//! Every input — a key press, a streamed delta, a log line, an approval
//! request, a disconnect — becomes a [`Msg`]. [`update`](crate::update::update)
//! consumes a `Msg` (mutating the model) and returns [`Command`]s describing
//! side effects for the runtime to perform. This keeps `update` pure and the
//! effects explicit.

use ratatui::crossterm::event::KeyEvent;

use margaret_config::ThemeKind;
use margaret_protocol::session::Mode;

use crate::model::{ApprovalPrompt, Entry, InputPrompt};

/// Something that happened. The only way the model changes.
pub enum Msg {
    /// A key was pressed.
    Key(KeyEvent),
    /// A chunk of streamed assistant text (`session/messageDelta`).
    Delta(String),
    /// A chunk of streamed model reasoning (`session/reasoningDelta`).
    Reasoning(String),
    /// The agent is invoking a tool (`session/toolCall`).
    ToolCall { tool: String, arguments: String },
    /// A tool's previewed output (`session/toolResult`).
    ToolResult { content: String, is_error: bool },
    /// The current turn finished (`session/turnComplete`).
    TurnComplete,
    /// The agent is asking to run a tool (`session/requestApproval`).
    ApprovalRequested(ApprovalPrompt),
    /// The agent is asking the user a question (`session/requestInput`).
    InputRequested(InputPrompt),
    /// The session mode changed (`session/modeChanged`).
    ModeChanged(Mode),
    /// The agent presented a plan for review (`session/requestPlanReview`).
    PlanReviewRequested { plan: String, request_id: i64 },
    /// Replace the transcript with a restored session (`session/restore`).
    Restore(Vec<Entry>),
    /// Scroll the transcript: positive scrolls toward older content (up),
    /// negative toward the latest (down). From the mouse wheel.
    Scroll(i16),
    /// A left mouse-button press at a terminal cell. The runtime resolves
    /// double-clicks (and which message was hit) into [`Msg::SelectEntry`].
    Click { column: u16, row: u16 },
    /// Select the transcript entry at this index for retry (if it's a prompt).
    /// Produced by the runtime from a double-click.
    SelectEntry(usize),
    /// A captured stderr line from a child process.
    Log(String),
    /// The agent connection closed; the UI should exit.
    Disconnected,
}

/// A side effect for the runtime to carry out after an update.
pub enum Command {
    /// Submit a user turn to the agent (`session/prompt`).
    SendPrompt(String),
    /// Cancel the in-flight turn (`session/cancel`).
    Cancel,
    /// Answer a pending approval request (by its request id) with the decision.
    Respond(i64, bool),
    /// Answer a pending question (by its request id) with the user's answer.
    RespondInput(i64, String),
    /// Switch the session mode (`session/setMode`).
    SetMode(Mode),
    /// Answer a pending plan review (by its request id): approve, or request
    /// changes with `feedback`.
    RespondPlan {
        request_id: i64,
        approved: bool,
        feedback: String,
    },
    /// Persist the chosen theme to the user's config file.
    SaveTheme(ThemeKind),
    /// Rewind the agent's history to before the given user turn (0-based over
    /// real prompts) — the "retry from here" action.
    Rewind(u32),
}
