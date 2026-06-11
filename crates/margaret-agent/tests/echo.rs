//! Agent end-to-end tests: spawn the real compiled agent binary and drive it
//! over its stdio exactly as the TUI does. Kept offline/deterministic (no API
//! key, redirected config dirs). The full agent loop is exercised against the
//! `margaret-llm-mock` provider; the tool-routing path (`/tools`, `/call`) is
//! exercised for real; and the no-key path surfaces a clean error.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use margaret_protocol::{PROTOCOL_VERSION, PeerInfo, methods, session};
use margaret_rpc::{Handler, Peer, RpcError, connect};

/// Path to the sibling `margaret-llm-mock` binary (built under `--workspace`).
fn mock_llm_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_margaret-agent"))
        .parent()
        .expect("agent binary has a parent dir")
        .join("margaret-llm-mock")
}

/// Canned answer the fake client returns for any `session/requestInput`.
const CANNED_INPUT_ANSWER: &str = "user-says-go";

/// Stands in for the TUI: accumulates streamed deltas, answers approval
/// requests with a fixed decision (recording that one was seen), and answers
/// `ask`-tool questions with a fixed answer.
struct Collector {
    deltas: Arc<Mutex<String>>,
    /// Decision returned for `session/requestApproval` (None ⇒ deny).
    auto_approve: Option<bool>,
    /// Set true the first time an approval is requested.
    approval_seen: Arc<AtomicBool>,
}

#[async_trait]
impl Handler for Collector {
    async fn on_notification(&self, method: &str, params: serde_json::Value) {
        // Accumulate everything the TUI would render into one buffer: assistant
        // text plus tool activity (now its own toolCall/toolResult blocks).
        match method {
            methods::session::MESSAGE_DELTA => {
                if let Ok(delta) = serde_json::from_value::<session::MessageDelta>(params) {
                    self.deltas.lock().unwrap().push_str(&delta.text);
                }
            }
            methods::session::REASONING_DELTA => {
                if let Ok(delta) = serde_json::from_value::<session::ReasoningDelta>(params) {
                    self.deltas.lock().unwrap().push_str(&delta.text);
                }
            }
            methods::session::TOOL_CALL => {
                if let Ok(call) = serde_json::from_value::<session::ToolCall>(params) {
                    self.deltas
                        .lock()
                        .unwrap()
                        .push_str(&format!("⚙ {}({})\n", call.tool, call.arguments));
                }
            }
            methods::session::TOOL_RESULT => {
                if let Ok(res) = serde_json::from_value::<session::ToolResult>(params) {
                    self.deltas
                        .lock()
                        .unwrap()
                        .push_str(&format!("↳ {}\n", res.content));
                }
            }
            methods::session::MODE_CHANGED => {
                if let Ok(p) = serde_json::from_value::<session::ModeParams>(params) {
                    self.deltas
                        .lock()
                        .unwrap()
                        .push_str(&format!("[mode:{}]\n", p.mode.as_str()));
                }
            }
            methods::session::RESTORE => {
                if let Ok(p) = serde_json::from_value::<session::RestoreParams>(params) {
                    let mut buf = self.deltas.lock().unwrap();
                    buf.push_str(&format!("[restore n={}]\n", p.entries.len()));
                    for entry in p.entries {
                        match entry {
                            session::TranscriptEntry::User(t) => buf.push_str(&format!("U:{t}\n")),
                            session::TranscriptEntry::Assistant(t) => {
                                buf.push_str(&format!("A:{t}\n"))
                            }
                            session::TranscriptEntry::Plan(t) => buf.push_str(&format!("P:{t}\n")),
                            session::TranscriptEntry::Tool { tool, result, .. } => {
                                buf.push_str(&format!("T:{tool}:{result}\n"))
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    async fn on_request(
        &self,
        method: &str,
        _params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        match method {
            methods::session::REQUEST_APPROVAL => {
                self.approval_seen.store(true, Ordering::SeqCst);
                let approved = self.auto_approve.unwrap_or(false);
                Ok(serde_json::to_value(session::ApprovalResponse {
                    approved,
                })?)
            }
            methods::session::REQUEST_INPUT => Ok(serde_json::to_value(session::InputResponse {
                answer: CANNED_INPUT_ANSWER.to_string(),
            })?),
            // Always approve a presented plan (no feedback).
            methods::session::REQUEST_PLAN_REVIEW => {
                Ok(serde_json::to_value(session::PlanReviewResponse {
                    approved: true,
                    feedback: String::new(),
                })?)
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }
}

/// Spawn the agent with no extra environment (real `margaret-llm`, no key).
async fn start_agent() -> (Peer, Arc<Mutex<String>>) {
    start_agent_with(&[]).await
}

/// As [`start_agent`], with extra environment overrides.
async fn start_agent_with(extra_env: &[(&str, &str)]) -> (Peer, Arc<Mutex<String>>) {
    let (peer, deltas, _) = start_core(extra_env, None, ".").await;
    (peer, deltas)
}

/// Spawn the agent, complete the session handshake, and return its peer, the
/// shared delta buffer, and an "approval seen" flag. `auto_approve` is the
/// decision the fake client returns for any approval request. `extra_env`
/// overrides apply on top of the offline defaults. `workspace` is the session's
/// workspace root (where AGENTS.md / `.agents/skills` are discovered). The child
/// is owned by a detached waiter task.
async fn start_core(
    extra_env: &[(&str, &str)],
    auto_approve: Option<bool>,
    workspace: &str,
) -> (Peer, Arc<Mutex<String>>, Arc<AtomicBool>) {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_margaret-agent"));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Keep the agent (and the llm provider it spawns) offline and
        // deterministic: no API key from env or any config file. Redirect
        // HOME/XDG so no real ~/.config/margaret/config.toml can supply a key.
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("MARGARET_MODEL")
        .env(
            "HOME",
            std::env::temp_dir().join("margaret-test-empty-home"),
        )
        .env(
            "XDG_CONFIG_HOME",
            std::env::temp_dir().join("margaret-test-empty-xdg"),
        )
        .kill_on_drop(true);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("spawn agent");

    let stdout = child.stdout.take().unwrap();
    let stdin = child.stdin.take().unwrap();
    tokio::spawn(async move {
        let _ = child.wait().await;
    });

    let deltas = Arc::new(Mutex::new(String::new()));
    let approval_seen = Arc::new(AtomicBool::new(false));
    let (peer, driver) = connect(
        stdout,
        stdin,
        Collector {
            deltas: Arc::clone(&deltas),
            auto_approve,
            approval_seen: Arc::clone(&approval_seen),
        },
    );
    tokio::spawn(driver.run());

    let init: session::InitializeResult = peer
        .request(
            methods::session::INITIALIZE,
            session::InitializeParams {
                protocol_version: PROTOCOL_VERSION.to_string(),
                client_info: PeerInfo {
                    name: "test-client".to_string(),
                    version: "0.0.0".to_string(),
                },
                workspace: workspace.to_string(),
            },
        )
        .await
        .expect("session/initialize");
    assert_eq!(init.server_info.name, "margaret-agent");

    (peer, deltas, approval_seen)
}

/// Send one prompt and return everything streamed back for that turn.
///
/// The request resolves only after `turnComplete`, which the agent sends after
/// every delta — and notifications are processed in wire order — so the buffer
/// is complete by the time this returns.
async fn prompt(peer: &Peer, deltas: &Arc<Mutex<String>>, text: &str) -> String {
    deltas.lock().unwrap().clear();
    let _: session::PromptResult = peer
        .request(
            methods::session::PROMPT,
            session::PromptParams {
                text: text.to_string(),
            },
        )
        .await
        .expect("session/prompt");
    deltas.lock().unwrap().clone()
}

/// Switch the session mode (mirrors the TUI's Tab / `/plan` / `/build`).
async fn set_mode(peer: &Peer, mode: session::Mode) {
    peer.notify(methods::session::SET_MODE, session::ModeParams { mode })
        .await
        .expect("send setMode");
}

#[tokio::test]
async fn agent_surfaces_llm_error_without_api_key() {
    // With no API key, a normal prompt drives the agent loop, which calls the
    // llm provider; the provider fails fast and the agent streams the error.
    let (peer, deltas) = start_agent().await;
    let reply = prompt(&peer, &deltas, "hello there").await;
    assert!(
        reply.to_lowercase().contains("error"),
        "expected an error to be surfaced, got: {reply}"
    );
    assert!(
        reply.contains("OPENROUTER_API_KEY"),
        "error should mention the missing key, got: {reply}"
    );
}

#[tokio::test]
async fn agent_routes_tool_calls_to_tool_servers() {
    let (peer, deltas) = start_agent().await;

    // `/tools` should reflect the fs server's manifest discovered via tools/list.
    let listed = prompt(&peer, &deltas, "/tools").await;
    assert!(
        listed.contains("read_file"),
        "tools list should include read_file: {listed}"
    );
    assert!(
        listed.contains("list_dir"),
        "tools list should include list_dir: {listed}"
    );

    // `/call` should route to the fs server and stream its output back.
    let listing = prompt(&peer, &deltas, "/call list_dir {\"path\": \".\"}").await;
    assert!(
        listing.contains("Cargo.toml"),
        "list_dir of the crate dir should include Cargo.toml: {listing}"
    );
}

#[tokio::test]
async fn agent_loop_runs_tool_call_then_final_answer() {
    // The mock provider scripts: first completion → list_dir tool call; after
    // the tool result → final text "TASK COMPLETE". This exercises the whole
    // loop (model → tool/call → result → model) with no network.
    let mock = mock_llm_path();
    let (peer, deltas) = start_agent_with(&[("MARGARET_LLM_BIN", mock.to_str().unwrap())]).await;

    let reply = prompt(&peer, &deltas, "list the files here").await;
    assert!(
        reply.contains("list_dir"),
        "transcript should show the routed tool call: {reply}"
    );
    assert!(
        reply.contains("Cargo.toml"),
        "tool result preview should include a real dir entry: {reply}"
    );
    assert!(
        reply.contains("TASK COMPLETE"),
        "the model's final answer should be streamed: {reply}"
    );
}

#[tokio::test]
async fn agent_routes_ask_to_user() {
    // The mock requests the built-in `ask` tool; the agent must NOT route it to a
    // tool server but ask the user via `session/requestInput`, feed the answer
    // back, and let the model finish. The fake client answers with a fixed string.
    let mock = mock_llm_path();
    let (peer, deltas) = start_agent_with(&[
        ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
        ("MOCK_LLM_TOOL", "ask"),
        (
            "MOCK_LLM_TOOL_ARGS",
            r#"{"question":"continue?","format":"confirm"}"#,
        ),
    ])
    .await;

    let reply = prompt(&peer, &deltas, "ask me something").await;
    assert!(
        reply.contains("⚙ ask"),
        "the ask tool call should be shown: {reply}"
    );
    assert!(
        reply.contains(CANNED_INPUT_ANSWER),
        "the user's answer should flow back as the tool result: {reply}"
    );
    assert!(
        reply.contains("TASK COMPLETE"),
        "the model should finish after getting the answer: {reply}"
    );
}

/// Make a fresh temp workspace dir under a unique name, cleaning any prior run.
fn temp_workspace(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("margaret-ctx-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

/// Write a minimal skill at `<ws>/<skills_root>/<name>/SKILL.md` whose rendered
/// body's first line is `GREET-MARKER` followed by a shell injection computing
/// `42` — a value absent from the command text, so a `42` in the output proves
/// the shell actually ran (vs. the placeholder being left literal).
fn write_greet_skill(ws: &std::path::Path, skills_parent: &str) {
    let dir = ws.join(skills_parent).join(".agents/skills/greet");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\ndescription: greet the user\n---\nGREET-MARKER !`echo $((6*7))`\n",
    )
    .unwrap();
}

#[tokio::test]
async fn nested_agents_md_is_auto_discovered_on_file_access() {
    // Root AGENTS.md is loaded at init; the nested one loads when the agent
    // touches a file under `sub/`. The mock reads `sub/x.txt`, then echoes the
    // system context — which must now contain both markers.
    let ws = temp_workspace("nested-agents");
    std::fs::write(ws.join("AGENTS.md"), "ROOT-GUIDANCE-MARKER").unwrap();
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    std::fs::write(ws.join("sub/AGENTS.md"), "SUB-GUIDANCE-MARKER").unwrap();

    let mock = mock_llm_path();
    let (peer, deltas, _) = start_core(
        &[
            ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
            ("MOCK_LLM_TOOL", "read_file"),
            ("MOCK_LLM_TOOL_ARGS", r#"{"path":"sub/x.txt"}"#),
            ("MOCK_LLM_ECHO_SYSTEM", "1"),
        ],
        None,
        ws.to_str().unwrap(),
    )
    .await;

    let reply = prompt(&peer, &deltas, "look at sub").await;
    assert!(
        reply.contains("ROOT-GUIDANCE-MARKER"),
        "root AGENTS.md should be seeded at init: {reply}"
    );
    assert!(
        reply.contains("SUB-GUIDANCE-MARKER"),
        "nested AGENTS.md should load when a file under sub/ is accessed: {reply}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn skill_tool_loads_and_renders_a_project_skill() {
    // A skill in the workspace root's `.agents/skills` is discovered at init; the
    // mock invokes it; the agent renders the body and feeds it back, then
    // finishes. Shell-injection is opt-in, so enable it here and assert it ran.
    let ws = temp_workspace("skill-static");
    write_greet_skill(&ws, ".");

    let mock = mock_llm_path();
    let (peer, deltas, _) = start_core(
        &[
            ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
            ("MOCK_LLM_TOOL", "skill"),
            ("MOCK_LLM_TOOL_ARGS", r#"{"name":"greet"}"#),
            ("MARGARET_SKILL_SHELL", "1"),
        ],
        None,
        ws.to_str().unwrap(),
    )
    .await;

    let reply = prompt(&peer, &deltas, "use the greet skill").await;
    assert!(
        reply.contains("⚙ skill"),
        "skill call should be shown: {reply}"
    );
    assert!(
        reply.contains("GREET-MARKER"),
        "the skill body should be rendered into the result: {reply}"
    );
    assert!(
        reply.contains("42"),
        "the body's `!`cmd`` injection should run when enabled: {reply}"
    );
    assert!(
        reply.contains("TASK COMPLETE"),
        "the model should finish: {reply}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn skill_shell_injection_is_off_by_default() {
    // The same skill, without enabling shell-injection: the `!`cmd`` placeholder
    // is left literal, so the computed `42` never appears.
    let ws = temp_workspace("skill-noshell");
    write_greet_skill(&ws, ".");

    let mock = mock_llm_path();
    let (peer, deltas, _) = start_core(
        &[
            ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
            ("MOCK_LLM_TOOL", "skill"),
            ("MOCK_LLM_TOOL_ARGS", r#"{"name":"greet"}"#),
        ],
        None,
        ws.to_str().unwrap(),
    )
    .await;

    let reply = prompt(&peer, &deltas, "use the greet skill").await;
    assert!(
        reply.contains("GREET-MARKER"),
        "the skill body should still render: {reply}"
    );
    assert!(
        !reply.contains("42"),
        "shell-injection must not run by default: {reply}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn skill_is_discovered_dynamically_along_an_accessed_path() {
    // The `greet` skill exists only under `sub/.agents/skills`, so it is NOT
    // advertised at init. The mock first reads a file in `sub/` (which discovers
    // the nested skill), then invokes it. If discovery hadn't run, the call would
    // fail with "unknown skill".
    let ws = temp_workspace("skill-dynamic");
    write_greet_skill(&ws, "sub");

    let mock = mock_llm_path();
    let (peer, deltas, _) = start_core(
        &[
            ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
            ("MOCK_LLM_TOOL", "read_file"),
            ("MOCK_LLM_TOOL_ARGS", r#"{"path":"sub/x.txt"}"#),
            ("MOCK_LLM_TOOL2", "skill"),
            ("MOCK_LLM_TOOL2_ARGS", r#"{"name":"greet"}"#),
        ],
        None,
        ws.to_str().unwrap(),
    )
    .await;

    let reply = prompt(&peer, &deltas, "explore sub then greet").await;
    assert!(
        reply.contains("GREET-MARKER"),
        "the skill discovered along the read path should render: {reply}"
    );
    assert!(
        !reply.contains("unknown skill"),
        "the skill must have been discovered before invocation: {reply}"
    );
    assert!(
        reply.contains("TASK COMPLETE"),
        "the model should finish: {reply}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn plan_mode_present_plan_approves_writes_plan_md_and_builds() {
    // In plan mode the mock calls `present_plan`; the (fake) user approves, so
    // the agent writes PLAN.md, flips to build mode, and the model finishes.
    let ws = temp_workspace("plan-approve");
    let mock = mock_llm_path();
    let (peer, deltas, _) = start_core(
        &[
            ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
            ("MOCK_LLM_TOOL", "present_plan"),
            ("MOCK_LLM_TOOL_ARGS", r#"{"plan":"1. add the thing"}"#),
        ],
        None,
        ws.to_str().unwrap(),
    )
    .await;

    set_mode(&peer, session::Mode::Plan).await;
    tokio::time::sleep(Duration::from_millis(200)).await; // let setMode land first

    let reply = prompt(&peer, &deltas, "plan a feature").await;
    assert!(
        reply.contains("⚙ present_plan"),
        "the plan presentation should be shown: {reply}"
    );
    assert!(
        reply.contains("[mode:build]"),
        "approval should flip to build mode: {reply}"
    );
    assert!(
        reply.contains("TASK COMPLETE"),
        "build should proceed after approval: {reply}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("PLAN.md")).ok().as_deref(),
        Some("1. add the thing"),
        "the approved plan should be written to PLAN.md"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn plan_mode_drops_write_tools_from_the_manifest() {
    // The agent should not even advertise mutating tools while planning.
    let mock = mock_llm_path();
    let (peer, deltas) = start_agent_with(&[
        ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
        ("MOCK_LLM_ECHO_TOOLS", "1"),
    ])
    .await;

    // Build mode (default): write tools are present.
    let build_tools = prompt(&peer, &deltas, "list tools").await;
    assert!(
        build_tools.contains("write_file") && build_tools.contains("read_file"),
        "build mode should advertise read and write tools: {build_tools}"
    );

    // Plan mode: only read-only tools (plus built-ins) remain.
    set_mode(&peer, session::Mode::Plan).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let plan_tools = prompt(&peer, &deltas, "list tools").await;
    assert!(
        plan_tools.contains("read_file")
            && plan_tools.contains("search")
            && plan_tools.contains("present_plan"),
        "plan mode should keep read-only tools and present_plan: {plan_tools}"
    );
    assert!(
        !plan_tools.contains("write_file")
            && !plan_tools.contains("edit_file")
            && !plan_tools.contains("run_bash"),
        "plan mode must drop all mutating tools: {plan_tools}"
    );
}

#[tokio::test]
async fn plan_mode_refuses_mutating_tools() {
    // In plan mode a mutating tool (write_file) is denied before it runs.
    let ws = temp_workspace("plan-gating");
    let target = ws.join("should-not-exist.txt");
    let args = format!(
        "{{\"path\":{},\"contents\":\"nope\"}}",
        serde_json::to_string(&target.to_string_lossy().into_owned()).unwrap()
    );
    let mock = mock_llm_path();
    let (peer, deltas, _) = start_core(
        &[
            ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
            ("MOCK_LLM_TOOL", "write_file"),
            ("MOCK_LLM_TOOL_ARGS", &args),
        ],
        None,
        ws.to_str().unwrap(),
    )
    .await;

    set_mode(&peer, session::Mode::Plan).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let reply = prompt(&peer, &deltas, "edit the file").await;
    assert!(
        reply.contains("plan mode"),
        "the mutating tool should be refused in plan mode: {reply}"
    );
    assert!(
        !target.exists(),
        "plan mode must not let a write hit disk: {}",
        target.display()
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn sessions_save_list_and_resume() {
    // A turn auto-saves; `/sessions` lists it; `/resume 1` repaints the
    // transcript; `/new` clears it. HOME is redirected in `start_core`, so the
    // session files land under a temp home, keyed by this temp workspace.
    let ws = temp_workspace("sessions");
    let mock = mock_llm_path();
    let (peer, deltas, _) = start_core(
        &[("MARGARET_LLM_BIN", mock.to_str().unwrap())],
        None,
        ws.to_str().unwrap(),
    )
    .await;

    // One real turn (mock: list_dir then TASK COMPLETE) — auto-saved on complete.
    let reply = prompt(&peer, &deltas, "remember this").await;
    assert!(reply.contains("TASK COMPLETE"), "turn ran: {reply}");

    // The session is listed with the prompt as its title.
    let listed = prompt(&peer, &deltas, "/sessions").await;
    assert!(
        listed.contains("remember this"),
        "the saved session should be listed by title: {listed}"
    );

    // Resume it → the agent repaints the transcript with the prior conversation.
    let resumed = prompt(&peer, &deltas, "/resume 1").await;
    assert!(
        resumed.contains("[restore n="),
        "resume should send a restore: {resumed}"
    );
    assert!(
        resumed.contains("U:remember this") && resumed.contains("TASK COMPLETE"),
        "restored transcript should carry the prior turn: {resumed}"
    );

    // `/new` clears to an empty transcript.
    let fresh = prompt(&peer, &deltas, "/new").await;
    assert!(
        fresh.contains("[restore n=0]"),
        "/new should clear the transcript: {fresh}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn agent_restarts_a_crashed_tool_server() {
    // Run only the crashy test server. `/call` bypasses the model, so no llm is
    // needed — but point at the mock to keep startup fast/offline.
    let mock = mock_llm_path();
    let (peer, deltas) = start_agent_with(&[
        ("MARGARET_TOOL_SERVERS", "margaret-tool-crashy"),
        ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
    ])
    .await;

    // Alive to begin with.
    let before = prompt(&peer, &deltas, "/call ping {}").await;
    assert!(
        before.contains("pong"),
        "server should start alive: {before}"
    );

    // Crash it (the call fails because the process dies mid-request).
    let _ = prompt(&peer, &deltas, "/call crash {}").await;

    // The supervisor should respawn it; poll until ping works again.
    let mut restarted = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if prompt(&peer, &deltas, "/call ping {}")
            .await
            .contains("pong")
        {
            restarted = true;
            break;
        }
    }
    assert!(restarted, "crashed tool server should have been restarted");
}

#[tokio::test]
async fn agent_forwards_streamed_deltas() {
    // With MOCK_LLM_STREAM, the mock streams the final answer as `llm/delta`
    // notifications and returns *empty* content. So the text can only reach us
    // via the streaming path (llm → agent → TUI) — the agent's non-streaming
    // fallback would emit nothing.
    let mock = mock_llm_path();
    let (peer, deltas) = start_agent_with(&[
        ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
        ("MOCK_LLM_STREAM", "1"),
    ])
    .await;

    let reply = prompt(&peer, &deltas, "stream something").await;
    assert!(
        reply.contains("TASK COMPLETE"),
        "streamed text must arrive via llm/delta: {reply}"
    );
}

#[tokio::test]
async fn agent_forwards_streamed_reasoning() {
    // With MOCK_LLM_REASONING, the mock streams a line of reasoning as
    // `llm/reasoningDelta`; the agent must forward it as `session/reasoningDelta`
    // (its own block), alongside the streamed answer.
    let mock = mock_llm_path();
    let (peer, deltas) = start_agent_with(&[
        ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
        ("MOCK_LLM_REASONING", "1"),
        ("MOCK_LLM_STREAM", "1"),
    ])
    .await;

    let reply = prompt(&peer, &deltas, "reason about this").await;
    assert!(
        reply.contains("Thinking about the request."),
        "reasoning must arrive via session/reasoningDelta: {reply}"
    );
    assert!(
        reply.contains("TASK COMPLETE"),
        "the answer must still arrive: {reply}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_cancels_in_flight_turn() {
    // The mock sleeps 3s before replying; we cancel ~300ms in. The turn should
    // abort with "[cancelled]" and never deliver the delayed reply.
    let mock = mock_llm_path();
    let (peer, deltas) = start_agent_with(&[
        ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
        ("MOCK_LLM_DELAY_MS", "3000"),
    ])
    .await;

    let turn = {
        let peer = peer.clone();
        let deltas = Arc::clone(&deltas);
        tokio::spawn(async move { prompt(&peer, &deltas, "do something slow").await })
    };

    tokio::time::sleep(Duration::from_millis(300)).await;
    peer.notify(methods::session::CANCEL, serde_json::json!({}))
        .await
        .expect("send cancel");

    let reply = turn.await.expect("turn task");
    assert!(
        reply.contains("[cancelled]"),
        "turn should report cancellation: {reply}"
    );
    assert!(
        !reply.contains("delayed reply"),
        "the delayed reply must not arrive: {reply}"
    );
}

#[tokio::test]
async fn approved_mutating_tool_runs() {
    // `write_file` is mutating ⇒ default policy prompts. The client approves,
    // so the file is written and the run completes.
    let target = std::env::temp_dir().join("margaret-approval-approved.txt");
    let _ = std::fs::remove_file(&target);
    let args = format!(
        "{{\"path\":{},\"contents\":\"approved!\"}}",
        serde_json::to_string(&target.to_string_lossy().into_owned()).unwrap()
    );
    let mock = mock_llm_path();
    let (peer, deltas, seen) = start_core(
        &[
            ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
            ("MOCK_LLM_TOOL", "write_file"),
            ("MOCK_LLM_TOOL_ARGS", &args),
        ],
        Some(true),
        ".",
    )
    .await;

    let reply = prompt(&peer, &deltas, "write the file").await;
    assert!(
        seen.load(Ordering::SeqCst),
        "approval should have been requested"
    );
    assert!(reply.contains("wrote"), "tool should have run: {reply}");
    assert!(
        reply.contains("TASK COMPLETE"),
        "run should finish: {reply}"
    );
    assert_eq!(
        std::fs::read_to_string(&target).ok().as_deref(),
        Some("approved!"),
        "approved write should have hit disk"
    );
    let _ = std::fs::remove_file(&target);
}

#[tokio::test]
async fn denied_mutating_tool_is_skipped() {
    // Same setup, but the client denies: the file must not be written and the
    // model sees a "denied by user" result.
    let target = std::env::temp_dir().join("margaret-approval-denied.txt");
    let _ = std::fs::remove_file(&target);
    let args = format!(
        "{{\"path\":{},\"contents\":\"should-not-exist\"}}",
        serde_json::to_string(&target.to_string_lossy().into_owned()).unwrap()
    );
    let mock = mock_llm_path();
    let (peer, deltas, seen) = start_core(
        &[
            ("MARGARET_LLM_BIN", mock.to_str().unwrap()),
            ("MOCK_LLM_TOOL", "write_file"),
            ("MOCK_LLM_TOOL_ARGS", &args),
        ],
        Some(false),
        ".",
    )
    .await;

    let reply = prompt(&peer, &deltas, "write the file").await;
    assert!(
        seen.load(Ordering::SeqCst),
        "approval should have been requested"
    );
    assert!(
        reply.contains("denied by user"),
        "the denial should be shown: {reply}"
    );
    assert!(
        !target.exists(),
        "denied write must not hit disk: {}",
        target.display()
    );
    let _ = std::fs::remove_file(&target);
}
