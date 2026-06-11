//! `margaret-tool-core` — the runtime every tool server is built on.
//!
//! A tool process implements one or more [`Tool`]s and hands them to
//! [`serve_tools`], which runs a **synchronous** JSON-RPC server over
//! stdin/stdout: read a request, dispatch it, write the response, repeat. Tool
//! servers have no concurrency to exploit — they handle one call at a time — so
//! they need no async runtime (see `ARCHITECTURE.md` §8, §10).
//!
//! Argument schemas come from the tool's own Rust types via [`input_schema`],
//! so the schema handed to the model and the deserializer that validates the
//! call share a single definition.

use margaret_protocol::{
    InitializeParams, InitializeResult, PROTOCOL_VERSION, PeerInfo, methods,
    tools::{CallParams, CallResult, ListResult, ToolSpec},
};
use margaret_rpc::{RpcError, frame};
use schemars::JsonSchema;

pub use margaret_protocol::tools::Risk;

/// A single tool: its identity, risk class, argument schema, and behaviour.
///
/// `call` returns `anyhow::Result<String>`; an `Err` is reported to the agent
/// as a `CallResult { is_error: true }` (a *successful* RPC carrying a failure
/// the model can read), never as a transport error.
pub trait Tool {
    /// Unique tool name, e.g. `read_file`.
    fn name(&self) -> &str;
    /// One-line description shown to the model.
    fn description(&self) -> &str;
    /// Risk class driving the agent's approval policy.
    fn risk(&self) -> Risk;
    /// JSON Schema for this tool's arguments (build it with [`input_schema`]).
    fn input_schema(&self) -> serde_json::Value;
    /// Run the tool with the model-supplied `arguments`.
    fn call(&self, arguments: serde_json::Value) -> anyhow::Result<String>;
}

/// Generate the JSON Schema for a tool's argument struct.
///
/// The struct should derive `serde::Deserialize` (to parse the call) and
/// `schemars::JsonSchema` (this schema).
pub fn input_schema<T: JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(T)).expect("json schema serializes")
}

/// Run a tool server over this process's stdin/stdout until the agent
/// disconnects (EOF). `server_name` identifies the server in the `initialize`
/// handshake; logs go to stderr (stdout is the protocol channel).
pub fn serve_tools(server_name: &str, tools: Vec<Box<dyn Tool>>) -> anyhow::Result<()> {
    // `try_init` so multiple tool servers in one test process don't panic.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
    tracing::info!(
        server = server_name,
        tool_count = tools.len(),
        "tool server starting"
    );

    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();

    while let Some(inbound) = frame::read(&mut reader)? {
        // Tool servers only ever receive requests.
        if let frame::Inbound::Request { id, method, params } = inbound {
            let result = handle(server_name, &tools, &method, params);
            frame::write_response(&mut writer, id, result)?;
        }
    }

    tracing::info!(server = server_name, "tool server shutting down");
    Ok(())
}

/// Answer one request: `initialize`, `tools/list`, or `tools/call`.
fn handle(
    server_name: &str,
    tools: &[Box<dyn Tool>],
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
                    name: server_name.to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                },
                capabilities: Default::default(),
            };
            Ok(serde_json::to_value(result)?)
        }
        methods::tools::LIST => {
            let specs: Vec<ToolSpec> = tools
                .iter()
                .map(|tool| ToolSpec {
                    name: tool.name().to_string(),
                    description: tool.description().to_string(),
                    input_schema: tool.input_schema(),
                    risk: tool.risk(),
                })
                .collect();
            Ok(serde_json::to_value(ListResult { tools: specs })?)
        }
        methods::tools::CALL => {
            let params: CallParams = serde_json::from_value(params)?;
            let tool = tools
                .iter()
                .find(|tool| tool.name() == params.name)
                .ok_or_else(|| {
                    RpcError::invalid_params(format!("unknown tool: {}", params.name))
                })?;

            let result = match tool.call(params.arguments) {
                Ok(content) => CallResult {
                    content,
                    is_error: false,
                },
                Err(err) => CallResult {
                    content: format!("{err:#}"),
                    is_error: true,
                },
            };
            Ok(serde_json::to_value(result)?)
        }
        other => Err(RpcError::method_not_found(other)),
    }
}
