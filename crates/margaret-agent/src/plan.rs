//! The built-in `present_plan` tool (plan mode).
//!
//! Like [`ask`](crate::ask) and [`skill`](crate::skill), `present_plan` is
//! handled by the agent rather than routed to a tool server. It is advertised
//! only while the session is in [`Mode::Plan`](margaret_protocol::session::Mode):
//! the model investigates with read-only tools, then calls `present_plan` with
//! its finished plan. The agent shows it to the user (`session/requestPlanReview`)
//! and, on approval, saves `PLAN.md`, switches to build mode, and implements it.
//! The dispatch lives on `AgentHandler::present_plan` (it needs the session mode,
//! peer, and workspace); this module owns the manifest entry the model sees.

use margaret_protocol::llm::ToolDef;
use serde::Deserialize;

/// The model-facing name of the built-in tool.
pub const PRESENT_PLAN_TOOL: &str = "present_plan";

/// The model's arguments to `present_plan`.
#[derive(Debug, Deserialize)]
pub struct PlanArgs {
    /// The proposed plan, as Markdown.
    pub plan: String,
}

/// The manifest entry advertised to the model while in plan mode.
pub fn tool_def() -> ToolDef {
    ToolDef {
        name: PRESENT_PLAN_TOOL.to_string(),
        description: "Present your finished plan for the user to approve or revise. Call this \
            only once your read-only investigation is complete. If the user requests changes, \
            revise and call it again; on approval the plan is saved to PLAN.md and you switch to \
            build mode to implement it."
            .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "plan": {
                    "type": "string",
                    "description": "The step-by-step plan, as Markdown."
                }
            },
            "required": ["plan"]
        }),
    }
}
