//! `margaret-tool-crashy` — a test-only tool server for supervision tests.
//!
//! Exposes two tools:
//! - `ping` — returns `pong` (proves the server is alive).
//! - `crash` — exits the process immediately (the agent should restart it).
//!
//! Not part of the shipped tool set; the agent only launches it when
//! `MARGARET_TOOL_SERVERS` names it.

use margaret_tool_core::{Risk, Tool, input_schema, serve_tools};

/// `ping` — liveness probe.
struct Ping;

impl Tool for Ping {
    fn name(&self) -> &str {
        "ping"
    }
    fn description(&self) -> &str {
        "Return 'pong'."
    }
    fn risk(&self) -> Risk {
        Risk::ReadOnly
    }
    fn input_schema(&self) -> serde_json::Value {
        input_schema::<()>()
    }
    fn call(&self, _arguments: serde_json::Value) -> anyhow::Result<String> {
        Ok("pong".to_string())
    }
}

/// `crash` — terminate the process to simulate a tool-server failure.
struct Crash;

impl Tool for Crash {
    fn name(&self) -> &str {
        "crash"
    }
    fn description(&self) -> &str {
        "Exit the tool-server process immediately (for testing restart)."
    }
    fn risk(&self) -> Risk {
        Risk::Dangerous
    }
    fn input_schema(&self) -> serde_json::Value {
        input_schema::<()>()
    }
    fn call(&self, _arguments: serde_json::Value) -> anyhow::Result<String> {
        std::process::exit(1);
    }
}

fn main() -> anyhow::Result<()> {
    serve_tools(
        "margaret-tool-crashy",
        vec![Box::new(Ping), Box::new(Crash)],
    )
}
