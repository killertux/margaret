//! Tool-server supervision.
//!
//! Spawns the configured tool-server processes, performs the `initialize`
//! handshake, aggregates their `tools/list` manifests, and routes `tools/call`
//! to the owning server. Each server is supervised: if it exits, it is
//! respawned and the routing table's peer for it is swapped in place, so tool
//! names keep resolving across a restart. See `ARCHITECTURE.md` §8 and §10.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use margaret_protocol::{
    InitializeParams, InitializeResult, PROTOCOL_VERSION, PeerInfo, methods,
    tools::{CallParams, CallResult, ListResult, Risk, ToolSpec},
};
use margaret_rpc::{NoopHandler, Peer, connect};
use tokio::process::{Child, Command};

/// Default tool servers; overridable via `MARGARET_TOOL_SERVERS` (comma list).
const DEFAULT_TOOL_SERVERS: &[&str] = &[
    "margaret-tool-fs",
    "margaret-tool-bash",
    "margaret-tool-search",
];

/// Delay before respawning a server that exited, to avoid a hot crash loop.
const RESTART_BACKOFF: Duration = Duration::from_millis(200);

/// A supervised tool server. Its `peer` is replaced on each restart.
struct ServerHandle {
    name: String,
    peer: Mutex<Peer>,
}

impl ServerHandle {
    fn current_peer(&self) -> Peer {
        self.peer.lock().expect("peer mutex poisoned").clone()
    }

    fn set_peer(&self, peer: Peer) {
        *self.peer.lock().expect("peer mutex poisoned") = peer;
    }
}

/// The agent's view of every available tool and how to reach it.
pub struct ToolRegistry {
    specs: Vec<ToolSpec>,
    by_name: HashMap<String, Arc<ServerHandle>>,
}

impl ToolRegistry {
    /// Launch every configured tool server, aggregate their manifests, and
    /// supervise each for restart. A server that fails to start is logged and
    /// skipped — the session still runs, just without those tools.
    pub async fn launch() -> Self {
        let mut specs = Vec::new();
        let mut by_name = HashMap::new();

        for name in configured_servers() {
            match spawn_and_handshake(&name).await {
                Ok((peer, child, tools)) => {
                    let handle = Arc::new(ServerHandle {
                        name: name.clone(),
                        peer: Mutex::new(peer),
                    });
                    for spec in tools {
                        if by_name.contains_key(&spec.name) {
                            tracing::warn!(tool = %spec.name, "duplicate tool name; ignoring");
                            continue;
                        }
                        by_name.insert(spec.name.clone(), Arc::clone(&handle));
                        specs.push(spec);
                    }
                    tokio::spawn(supervise(handle, child));
                }
                Err(err) => tracing::warn!(server = %name, error = %err, "tool server unavailable"),
            }
        }

        tracing::info!(tool_count = specs.len(), "tool registry ready");
        Self { specs, by_name }
    }

    /// Every available tool's manifest, in stable order.
    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    /// The risk class of a tool, if it is known.
    pub fn risk(&self, name: &str) -> Option<Risk> {
        self.specs
            .iter()
            .find(|spec| spec.name == name)
            .map(|spec| spec.risk)
    }

    /// Route a `tools/call` to the server that owns `name`, using its current peer.
    pub async fn call(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> anyhow::Result<CallResult> {
        let handle = self
            .by_name
            .get(name)
            .cloned()
            .with_context(|| format!("unknown tool: {name}"))?;
        handle
            .current_peer()
            .request(
                methods::tools::CALL,
                CallParams {
                    name: name.to_string(),
                    arguments,
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("tools/call failed: {e}"))
    }
}

/// Watch a server's process; when it exits, respawn it and swap in the new peer.
/// Gives up (stops supervising) if a respawn fails.
async fn supervise(handle: Arc<ServerHandle>, mut child: Child) {
    loop {
        let status = child.wait().await;
        tracing::warn!(server = %handle.name, ?status, "tool server exited; restarting");
        tokio::time::sleep(RESTART_BACKOFF).await;

        match spawn_and_handshake(&handle.name).await {
            Ok((peer, new_child, _tools)) => {
                handle.set_peer(peer);
                child = new_child;
                tracing::info!(server = %handle.name, "tool server restarted");
            }
            Err(err) => {
                tracing::error!(server = %handle.name, error = %err, "restart failed; giving up");
                return;
            }
        }
    }
}

/// Spawn one tool server, run the handshake, and fetch its tool manifest.
/// Returns the peer, the child (for the supervisor to own), and the manifest.
async fn spawn_and_handshake(name: &str) -> anyhow::Result<(Peer, Child, Vec<ToolSpec>)> {
    let mut child = Command::new(sibling_binary(name))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Tool logs join the agent's stderr, which the TUI captures.
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning {name}"))?;

    let stdout = child.stdout.take().context("tool server has no stdout")?;
    let stdin = child.stdin.take().context("tool server has no stdin")?;

    let (peer, driver) = connect(stdout, stdin, NoopHandler);
    tokio::spawn(driver.run());

    let init: InitializeResult = peer
        .request(
            methods::INITIALIZE,
            InitializeParams {
                protocol_version: PROTOCOL_VERSION.to_string(),
                client_info: PeerInfo {
                    name: "margaret-agent".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                },
                capabilities: Default::default(),
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("initialize failed: {e}"))?;
    margaret_protocol::check_protocol_version(&init.protocol_version)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let list: ListResult = peer
        .request(methods::tools::LIST, ())
        .await
        .map_err(|e| anyhow::anyhow!("tools/list failed: {e}"))?;

    Ok((peer, child, list.tools))
}

/// The tool servers to launch: `MARGARET_TOOL_SERVERS` (comma-separated) if set,
/// else the built-in defaults.
fn configured_servers() -> Vec<String> {
    match std::env::var("MARGARET_TOOL_SERVERS") {
        Ok(list) => list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        Err(_) => DEFAULT_TOOL_SERVERS.iter().map(|s| s.to_string()).collect(),
    }
}

/// Resolve a sibling binary of this executable, falling back to `PATH`.
pub(crate) fn sibling_binary(name: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from(name))
}
