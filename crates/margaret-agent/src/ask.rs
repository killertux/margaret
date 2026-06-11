//! The built-in `ask` tool.
//!
//! Unlike the tool servers (which are isolated child processes with no channel
//! to the user), `ask` lets the model put a question *to the human*. The agent
//! advertises it in the tool manifest and intercepts the call instead of routing
//! it to a server, asking the TUI over `session/requestInput` — the same
//! agent→TUI request channel the approval flow uses. It is never gated by the
//! approval policy: it *is* the user interaction.

use margaret_protocol::{
    llm::ToolDef,
    methods,
    session::{AskFormat, InputRequest, InputResponse},
};
use margaret_rpc::Peer;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

/// The model-facing name of the built-in tool.
pub const ASK_TOOL: &str = "ask";

/// The model's arguments to `ask`.
#[derive(Debug, Deserialize)]
struct AskArgs {
    /// The question to put to the user.
    question: String,
    /// How the user answers (`text` if omitted).
    #[serde(default)]
    format: AskFormat,
    /// Choices for `select`/`multiselect`.
    #[serde(default)]
    options: Vec<String>,
}

/// The manifest entry advertised to the model for the built-in `ask` tool.
pub fn tool_def() -> ToolDef {
    ToolDef {
        name: ASK_TOOL.to_string(),
        description: "Ask the user a question and wait for their answer. Use when you need a \
            decision, clarification, or information only the user has. `format` selects how they \
            answer: \"text\" (free-form, the default), \"confirm\" (yes/no), \"select\" (pick one \
            of `options`), or \"multiselect\" (pick any subset of `options`). Provide `options` \
            for select/multiselect."
            .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question to put to the user."
                },
                "format": {
                    "type": "string",
                    "enum": ["text", "confirm", "select", "multiselect"],
                    "default": "text",
                    "description": "How the user answers."
                },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Choices for select/multiselect."
                }
            },
            "required": ["question"]
        }),
    }
}

/// Pose the question to the user over `session/requestInput` and return
/// `(answer, is_error)`. Races the request against `token` so cancelling the
/// turn aborts the wait, mirroring the approval flow.
pub async fn ask_user(peer: &Peer, arguments: &str, token: &CancellationToken) -> (String, bool) {
    let args: AskArgs = match serde_json::from_str(arguments) {
        Ok(args) => args,
        Err(err) => return (format!("invalid ask arguments: {err}"), true),
    };
    let request = InputRequest {
        question: args.question,
        format: args.format,
        options: args.options,
    };

    tokio::select! {
        biased;
        _ = token.cancelled() => ("[cancelled]".to_string(), true),
        result = peer.request::<_, InputResponse>(methods::session::REQUEST_INPUT, request) => {
            match result {
                Ok(response) => (response.answer, false),
                Err(err) => {
                    tracing::warn!(error = %err, "input request failed");
                    (format!("input request failed: {err}"), true)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_default_to_text_with_no_options() {
        let args: AskArgs = serde_json::from_str(r#"{"question":"go?"}"#).unwrap();
        assert_eq!(args.question, "go?");
        assert_eq!(args.format, AskFormat::Text);
        assert!(args.options.is_empty());
    }

    #[test]
    fn args_parse_select_with_options() {
        let args: AskArgs =
            serde_json::from_str(r#"{"question":"which?","format":"select","options":["a","b"]}"#)
                .unwrap();
        assert_eq!(args.format, AskFormat::Select);
        assert_eq!(args.options, vec!["a".to_string(), "b".to_string()]);
    }
}
