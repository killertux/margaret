//! `margaret-tool-bash` — the shell tool server.
//!
//! Hosts a single `run_bash` tool. Marked [`Risk::Dangerous`] so the agent's
//! approval policy gates it (arbitrary command execution).

use margaret_tool_core::{Risk, Tool, input_schema, serve_tools};
use schemars::JsonSchema;
use serde::Deserialize;

/// `run_bash` — run a shell command and return its combined output.
struct RunBash;

#[derive(Deserialize, JsonSchema)]
struct RunBashArgs {
    /// The shell command to execute (run via `sh -c`).
    command: String,
}

impl Tool for RunBash {
    fn name(&self) -> &str {
        "run_bash"
    }
    fn description(&self) -> &str {
        "Run a shell command via `sh -c` and return its combined stdout/stderr."
    }
    fn risk(&self) -> Risk {
        Risk::Dangerous
    }
    fn input_schema(&self) -> serde_json::Value {
        input_schema::<RunBashArgs>()
    }
    fn call(&self, arguments: serde_json::Value) -> anyhow::Result<String> {
        let args: RunBashArgs = serde_json::from_value(arguments)?;
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&args.command)
            .output()?;

        let mut out = String::new();
        out.push_str(&String::from_utf8_lossy(&output.stdout));
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&stderr);
        }
        if !output.status.success() {
            out.push_str(&format!("\n[exit status: {}]", output.status));
        }
        Ok(out)
    }
}

fn main() -> anyhow::Result<()> {
    serve_tools("margaret-tool-bash", vec![Box::new(RunBash)])
}
