//! `margaret-agent` — the orchestration process.
//!
//! It serves the `session/*` protocol toward the TUI, supervises the tool
//! servers (see [`tools`]) and the LLM provider (see [`llm`]), and runs the
//! agent loop: call the model, run any tool calls it requests, feed the
//! results back, repeat until the model answers.
//!
//! Debug slash commands bypass the model:
//! - `/tools` — list discovered tools
//! - `/call <name> <json-args>` — invoke a tool directly
//! - `/help` — list commands
//!
//! It is a JSON-RPC peer over its own **stdin/stdout** (the TUI drives it).
//! `stdout` carries protocol frames only; logs go to `stderr`.

mod ask;
mod llm;
mod plan;
mod skill;
mod tools;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use margaret_config::{Action, ApprovalPolicy, Provider};
use margaret_context::Skill;
use margaret_protocol::{
    PROTOCOL_VERSION, PeerInfo,
    llm::{CompleteParams, Message, Role, ToolDef},
    methods, session,
    session::Mode,
    tools::Risk,
};
use margaret_rpc::{Handler, Peer, RpcError, connect};
use margaret_session::{Session, SessionStore};
use tokio_util::sync::CancellationToken;

use crate::llm::{Chunk, LlmClient};
use crate::tools::ToolRegistry;

/// Safety bound on tool-call iterations within a single turn.
const MAX_STEPS: usize = 100;
/// System prompt seeded at session start.
const SYSTEM_PROMPT: &str = "You are Margaret, a precise coding assistant operating in a \
    terminal. You can read, write, edit, and search files and run shell commands via the \
    provided tools. Prefer tools over guessing. Keep replies concise.";

/// Serves the `session/*` methods toward the TUI and owns the agent loop.
struct AgentHandler {
    /// Our own peer, to stream notifications back. Set just after [`connect`].
    peer: Arc<OnceLock<Peer>>,
    /// Tool servers, launched on `session/initialize`.
    registry: Arc<OnceLock<ToolRegistry>>,
    /// LLM provider, launched on `session/initialize`.
    llm: Arc<OnceLock<LlmClient>>,
    /// The live conversation: history, loaded-AGENTS.md set, and session id.
    /// One lock so a reset (`/new`, `/resume`) swaps all three atomically.
    conversation: Arc<Mutex<Conversation>>,
    /// Model slug passed to the provider.
    model: String,
    /// OpenRouter API key (from config), injected into the llm child's env.
    api_key: Option<String>,
    /// LLM provider backend, injected into the llm child's env.
    provider: Provider,
    /// Approval policy keyed on tool risk.
    approval: ApprovalPolicy,
    /// Workspace root, from `session/initialize`. Used to discover AGENTS.md and
    /// skills, and as the cwd for skill shell-injection.
    workspace: Arc<OnceLock<PathBuf>>,
    /// Skills currently advertised to the model; grown as the agent navigates.
    /// Each carries a precedence rank (see [`AgentHandler::merge_skill`]).
    skills: Arc<Mutex<Vec<RankedSkill>>>,
    /// Whether skill bodies may run `!`cmd`` shell-injection. Off by default;
    /// opt in via config (`[skills] shell = true`) or `MARGARET_SKILL_SHELL=1`.
    skill_shell: bool,
    /// Session mode (plan / build). In plan mode mutating tools are gated off and
    /// the `present_plan` built-in is advertised. Orthogonal to the conversation
    /// (a resume keeps the current mode), so it has its own lock.
    mode: Arc<Mutex<Mode>>,
    /// Cancellation token for the in-flight turn; replaced at each turn start
    /// and tripped by a `session/cancel` notification.
    cancel: Arc<Mutex<CancellationToken>>,
    /// Set while a turn is running. Turns are single-flight: a `session/prompt`
    /// that arrives while one is in progress is rejected rather than run
    /// concurrently (which would interleave on `history`/`cancel`). The TUI
    /// already serializes via its own working flag; this defends the invariant
    /// against any other client.
    busy: Arc<AtomicBool>,
}

/// Clears [`AgentHandler::busy`] on drop, so a turn always releases the
/// single-flight lock — even on an early return or a panic mid-turn.
struct BusyGuard(Arc<AtomicBool>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The mutable state of the live conversation, behind one lock so `/new` and
/// `/resume` can swap it all atomically (no window where `history` has been
/// replaced but `session`/`loaded_agents` haven't).
struct Conversation {
    /// The full message history sent to the model.
    history: Vec<Message>,
    /// AGENTS.md files already injected into `history` (deduped by absolute path).
    loaded_agents: HashSet<PathBuf>,
    /// Identity of this conversation; its `messages` are `history`.
    session: SessionId,
}

/// The live session's identity (the conversation itself is the agent history).
struct SessionId {
    id: String,
    created: u64,
}

impl SessionId {
    /// A fresh, unsaved session.
    fn fresh() -> Self {
        SessionId {
            id: margaret_session::new_id(),
            created: margaret_session::now_secs(),
        }
    }
}

/// A discovered skill plus its precedence rank: higher wins on a name clash.
/// Personal skills get [`PERSONAL_RANK`]; project skills are ranked by directory
/// depth, so a closer (deeper) project skill overrides a more distant one.
struct RankedSkill {
    rank: usize,
    skill: Skill,
}

/// Rank for personal (`~/.margaret/skills`) skills — above any project skill.
const PERSONAL_RANK: usize = usize::MAX;

/// The agent's decision about a single tool call.
enum Decision {
    /// Run the tool.
    Proceed,
    /// Skip it; feed `reason` back to the model as the tool result.
    Denied(&'static str),
    /// The turn was cancelled while deciding.
    Cancelled,
}

impl AgentHandler {
    fn peer(&self) -> Peer {
        self.peer
            .get()
            .expect("peer initialized before handling")
            .clone()
    }

    /// Emit `text` as a single assistant delta (no artificial delay).
    async fn emit(&self, text: impl Into<String>) {
        let _ = self
            .peer()
            .notify(
                methods::session::MESSAGE_DELTA,
                session::MessageDelta { text: text.into() },
            )
            .await;
    }

    /// Open a tool-activity block in the TUI (separate from assistant text).
    async fn emit_tool_call(&self, tool: &str, arguments: &str) {
        let _ = self
            .peer()
            .notify(
                methods::session::TOOL_CALL,
                session::ToolCall {
                    tool: tool.to_string(),
                    arguments: arguments.to_string(),
                },
            )
            .await;
    }

    /// Close the current tool-activity block with its (previewed) output.
    async fn emit_tool_result(&self, content: &str, is_error: bool) {
        let _ = self
            .peer()
            .notify(
                methods::session::TOOL_RESULT,
                session::ToolResult {
                    content: content.to_string(),
                    is_error,
                },
            )
            .await;
    }

    /// Handle one user turn, then signal completion.
    async fn run_turn(&self, text: &str) {
        // Single-flight: reject a turn that arrives while one is already running
        // rather than interleave on shared state. `BusyGuard` clears the flag on
        // every exit path. (Cancellation is a notification, so Esc still works.)
        if self.busy.swap(true, Ordering::SeqCst) {
            self.emit("busy — finish or cancel the current turn first")
                .await;
            return;
        }
        let _busy = BusyGuard(Arc::clone(&self.busy));

        // Fresh cancellation token for this turn; `session/cancel` trips it.
        let token = CancellationToken::new();
        *self.cancel.lock().unwrap() = token.clone();

        // Any `/`-prefixed input is a command and never enters history, so the
        // agent's user-turn count stays aligned with the TUI's (which is what
        // `session/rewind` indexes into). Everything else is a model turn.
        if let Some(command) = text.strip_prefix('/') {
            self.run_command(command).await;
        } else {
            self.agent_loop(text, &token).await;
            // Persist the conversation after every real turn (crash-resilient).
            self.save_current();
        }

        let _ = self
            .peer()
            .notify(methods::session::TURN_COMPLETE, session::TurnComplete {})
            .await;
    }

    /// The core loop: model → tool calls → results → model, until it answers
    /// (or `token` is cancelled, or [`MAX_STEPS`] is hit).
    async fn agent_loop(&self, user_text: &str, token: &CancellationToken) {
        self.push(Message {
            role: Role::User,
            content: user_text.to_string(),
            tool_calls: vec![],
            tool_call_id: None,
        });

        let Some(llm) = self.llm.get() else {
            self.emit("llm provider is not initialized").await;
            return;
        };
        let tools = self.tool_defs();

        for _ in 0..MAX_STEPS {
            if token.is_cancelled() {
                self.emit("[cancelled]").await;
                return;
            }

            let params = CompleteParams {
                model: self.model.clone(),
                messages: self.conversation.lock().unwrap().history.clone(),
                tools: tools.clone(),
                stream_id: None, // assigned by LlmClient::complete
            };

            // Forward streamed chunks to the TUI live: answer text as
            // `session/messageDelta`, model reasoning as `session/reasoningDelta`
            // (its own block). The sink closes when the completion ends (or is
            // cancelled), ending the task.
            let (delta_tx, mut delta_rx) = tokio::sync::mpsc::unbounded_channel::<Chunk>();
            let streamed = Arc::new(AtomicBool::new(false));
            let forwarder = {
                let tui = self.peer();
                let streamed = Arc::clone(&streamed);
                tokio::spawn(async move {
                    while let Some(chunk) = delta_rx.recv().await {
                        match chunk {
                            Chunk::Text(text) => {
                                streamed.store(true, Ordering::Relaxed);
                                let _ = tui
                                    .notify(
                                        methods::session::MESSAGE_DELTA,
                                        session::MessageDelta { text },
                                    )
                                    .await;
                            }
                            Chunk::Reasoning(text) => {
                                let _ = tui
                                    .notify(
                                        methods::session::REASONING_DELTA,
                                        session::ReasoningDelta { text },
                                    )
                                    .await;
                            }
                        }
                    }
                })
            };

            // Race the completion against cancellation so a long call aborts.
            let result = tokio::select! {
                biased;
                _ = token.cancelled() => {
                    self.emit("[cancelled]").await;
                    return;
                }
                result = llm.complete(params, delta_tx) => match result {
                    Ok(result) => result,
                    Err(err) => {
                        self.emit(format!("error: {err}")).await;
                        return;
                    }
                },
            };

            // Drain buffered deltas before emitting anything else (ordering).
            let _ = forwarder.await;

            // If the provider didn't stream, surface the content once.
            if !streamed.load(Ordering::Relaxed) && !result.content.is_empty() {
                self.emit(result.content.clone()).await;
            }

            // Record the assistant turn (text and/or tool calls).
            self.push(Message {
                role: Role::Assistant,
                content: result.content,
                tool_calls: result.tool_calls.clone(),
                tool_call_id: None,
            });

            if result.tool_calls.is_empty() {
                return; // the model answered
            }

            for call in &result.tool_calls {
                if token.is_cancelled() {
                    self.emit("[cancelled]").await;
                    return;
                }

                // Gate the call through the approval policy before running it.
                // Tool activity is its own block in the TUI (toolCall/toolResult
                // notifications), kept out of the assistant's message stream.
                let content = match self.decide(&call.name, &call.arguments, token).await {
                    Decision::Cancelled => {
                        self.emit("[cancelled]").await;
                        return;
                    }
                    Decision::Denied(reason) => {
                        self.emit_tool_call(&call.name, &call.arguments).await;
                        self.emit_tool_result(reason, true).await;
                        reason.to_string()
                    }
                    Decision::Proceed => {
                        self.emit_tool_call(&call.name, &call.arguments).await;
                        // `ask`, `skill`, and `present_plan` are built-ins handled
                        // by the agent; everything else routes to a tool server.
                        let (content, is_error) = if call.name == ask::ASK_TOOL {
                            ask::ask_user(&self.peer(), &call.arguments, token).await
                        } else if call.name == plan::PRESENT_PLAN_TOOL {
                            self.present_plan(&call.arguments, token).await
                        } else if call.name == skill::SKILL_TOOL {
                            let skills = self.skills_snapshot();
                            // No skill shell-injection while planning (it'd act).
                            let shell = self.skill_shell && self.mode() == Mode::Build;
                            skill::invoke(&skills, self.workspace(), &call.arguments, token, shell)
                                .await
                        } else {
                            self.invoke_tool(&call.name, &call.arguments).await
                        };
                        self.emit_tool_result(&preview(&content), is_error).await;
                        if is_error {
                            tracing::warn!(tool = %call.name, "tool reported an error");
                        }
                        // Auto-discover AGENTS.md / skills along any path the tool
                        // touched, so deeper guidance loads as the agent navigates.
                        for path in path_arguments(&call.arguments) {
                            self.discover_along(&path).await;
                        }
                        content
                    }
                };

                self.push(Message {
                    role: Role::Tool,
                    content,
                    tool_calls: vec![],
                    tool_call_id: Some(call.id.clone()),
                });
            }
        }

        self.emit("[reached max tool steps]").await;
    }

    /// Apply the approval policy to a pending tool call.
    async fn decide(&self, name: &str, arguments: &str, token: &CancellationToken) -> Decision {
        // Unknown tools fall through to invocation, which reports the error.
        let risk = self.registry.get().and_then(|r| r.risk(name));

        // In plan mode, the agent investigates read-only: built-ins (ask / skill
        // / present_plan) and read-only tools proceed; anything that could mutate
        // is refused until the plan is approved.
        if self.mode() == Mode::Plan {
            let is_builtin = matches!(
                name,
                ask::ASK_TOOL | skill::SKILL_TOOL | plan::PRESENT_PLAN_TOOL
            );
            if is_builtin || risk == Some(Risk::ReadOnly) {
                return Decision::Proceed;
            }
            return Decision::Denied("plan mode: read-only until the plan is approved");
        }

        let action = risk.map_or(Action::Auto, |r| self.action_for(r));

        match action {
            Action::Auto => Decision::Proceed,
            Action::Deny => Decision::Denied("denied by policy"),
            Action::Prompt => {
                let risk = risk.unwrap_or(Risk::Mutating);
                tokio::select! {
                    biased;
                    _ = token.cancelled() => Decision::Cancelled,
                    approved = self.request_approval(name, arguments, risk) => {
                        if approved {
                            Decision::Proceed
                        } else {
                            Decision::Denied("denied by user")
                        }
                    }
                }
            }
        }
    }

    /// Map a tool's risk class to its configured action.
    fn action_for(&self, risk: Risk) -> Action {
        match risk {
            Risk::ReadOnly => self.approval.read_only,
            Risk::Mutating => self.approval.mutating,
            Risk::Dangerous => self.approval.dangerous,
        }
    }

    /// Ask the TUI to approve a tool call; any transport failure denies it.
    async fn request_approval(&self, name: &str, arguments: &str, risk: Risk) -> bool {
        let request = session::ApprovalRequest {
            tool: name.to_string(),
            arguments: arguments.to_string(),
            risk,
        };
        match self
            .peer()
            .request::<_, session::ApprovalResponse>(methods::session::REQUEST_APPROVAL, request)
            .await
        {
            Ok(response) => response.approved,
            Err(err) => {
                tracing::warn!(error = %err, "approval request failed; denying");
                false
            }
        }
    }

    /// The current session mode.
    fn mode(&self) -> Mode {
        *self.mode.lock().unwrap()
    }

    /// Switch the session mode: record it, steer the model with a transition
    /// system message, and tell the TUI so its banner stays in sync. A no-op if
    /// the mode is unchanged.
    async fn set_mode(&self, mode: Mode) {
        {
            let mut current = self.mode.lock().unwrap();
            if *current == mode {
                return;
            }
            *current = mode;
        }
        let directive = match mode {
            Mode::Plan => {
                "You are now in PLAN MODE. Investigate using read-only tools only \
                 (read_file, list_dir, search) — do not modify files or run mutating \
                 commands. When your plan is ready, call the `present_plan` tool."
            }
            Mode::Build => "You are now in BUILD MODE. Implement the approved plan.",
        };
        self.push(Message {
            role: Role::System,
            content: directive.to_string(),
            tool_calls: vec![],
            tool_call_id: None,
        });
        let _ = self
            .peer()
            .notify(methods::session::MODE_CHANGED, session::ModeParams { mode })
            .await;
        tracing::info!(mode = mode.as_str(), "session mode changed");
    }

    /// Handle the built-in `present_plan` tool: show the plan to the user and,
    /// on approval, save `PLAN.md`, switch to build mode, and signal "implement
    /// it". On a change request, feed the feedback back so the model revises.
    async fn present_plan(&self, arguments: &str, token: &CancellationToken) -> (String, bool) {
        let plan = match serde_json::from_str::<plan::PlanArgs>(arguments) {
            Ok(args) => args.plan,
            Err(err) => return (format!("invalid present_plan arguments: {err}"), true),
        };
        let request = session::PlanReviewRequest { plan: plan.clone() };
        let peer = self.peer();
        let response = tokio::select! {
            biased;
            _ = token.cancelled() => return ("[cancelled]".to_string(), true),
            result = peer.request::<_, session::PlanReviewResponse>(
                methods::session::REQUEST_PLAN_REVIEW,
                request,
            ) => result,
        };
        let response = match response {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(error = %err, "plan review request failed");
                return (format!("plan review failed: {err}"), true);
            }
        };

        if !response.approved {
            return (
                format!(
                    "The user requested changes:\n{}\nRevise the plan and call present_plan again.",
                    response.feedback
                ),
                false,
            );
        }

        // Approval authorises saving the plan; write it directly (not via a
        // mutating tool, which would double-prompt).
        let plan_path = self.workspace().join("PLAN.md");
        if let Err(err) = tokio::fs::write(&plan_path, &plan).await {
            tracing::warn!(error = %err, "could not write PLAN.md");
        }
        self.set_mode(Mode::Build).await;
        (
            "Plan approved and saved to PLAN.md — implement it now.".to_string(),
            false,
        )
    }

    /// Run one tool call, returning `(content, is_error)`.
    async fn invoke_tool(&self, name: &str, arguments: &str) -> (String, bool) {
        let args: serde_json::Value =
            serde_json::from_str(arguments).unwrap_or(serde_json::Value::Null);
        match self.registry.get() {
            Some(registry) => match registry.call(name, args).await {
                Ok(result) => (result.content, result.is_error),
                Err(err) => (format!("{err}"), true),
            },
            None => ("tools are not initialized".to_string(), true),
        }
    }

    fn push(&self, message: Message) {
        self.conversation.lock().unwrap().history.push(message);
    }

    /// Tool manifests advertised to the model: every tool-server tool, the
    /// built-in `ask` tool, and the built-in `skill` tool (the latter only when
    /// at least one model-invocable skill has been discovered). Rebuilt each
    /// turn, so newly discovered skills appear as the agent navigates.
    ///
    /// In **plan mode** only read-only server tools are offered — write/edit and
    /// other mutating tools are removed from the manifest entirely, so the model
    /// can't even attempt them (`decide` still refuses any that slip through).
    fn tool_defs(&self) -> Vec<ToolDef> {
        let plan_mode = self.mode() == Mode::Plan;
        let mut defs: Vec<ToolDef> = self
            .registry
            .get()
            .map(|registry| {
                registry
                    .specs()
                    .iter()
                    .filter(|spec| !plan_mode || spec.risk == Risk::ReadOnly)
                    .map(|spec| ToolDef {
                        name: spec.name.clone(),
                        description: spec.description.clone(),
                        input_schema: spec.input_schema.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        defs.push(ask::tool_def());
        let skills = self.skills_snapshot();
        if skills.iter().any(|s| s.model_invocable) {
            defs.push(skill::tool_def(&skills));
        }
        // In plan mode the model proposes rather than acts: offer `present_plan`.
        if plan_mode {
            defs.push(plan::tool_def());
        }
        defs
    }

    /// A snapshot of the currently advertised skills (rank stripped).
    fn skills_snapshot(&self) -> Vec<Skill> {
        self.skills
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.skill.clone())
            .collect()
    }

    /// The workspace root (set at `session/initialize`).
    fn workspace(&self) -> &Path {
        self.workspace.get().map_or(Path::new("."), |p| p.as_path())
    }

    /// Seed context at session start: the workspace-root AGENTS.md, the root
    /// `.agents/skills`, and the personal `~/.margaret/skills`. Nested sources
    /// load later via [`AgentHandler::discover_along`].
    fn seed_context(&self) {
        let workspace = self.workspace().to_path_buf();
        self.load_dir_context(&workspace, &workspace);
        if let Some(home) = dirs::home_dir() {
            for found in margaret_context::discover_personal_skills(&home) {
                self.merge_skill(found, PERSONAL_RANK);
            }
        }
    }

    /// Walk the directory chain from the workspace root down to `accessed`,
    /// loading any not-yet-seen AGENTS.md (into history) and `.agents/skills`
    /// (into the advertised skill list). Idempotent: each AGENTS.md loads once.
    async fn discover_along(&self, accessed: &Path) {
        let workspace = self.workspace().to_path_buf();
        for dir in margaret_context::ancestor_dirs(&workspace, accessed) {
            self.load_dir_context(&workspace, &dir);
        }
    }

    /// Load AGENTS.md and project skills declared directly in `dir` (relative to
    /// `workspace` for labelling and ranking).
    fn load_dir_context(&self, workspace: &Path, dir: &Path) {
        let agents_path = dir.join("AGENTS.md");
        let unseen = self
            .conversation
            .lock()
            .unwrap()
            .loaded_agents
            .insert(agents_path);
        if unseen && let Some(text) = margaret_context::load_agents_md(dir) {
            let rel = dir.strip_prefix(workspace).unwrap_or(dir);
            let label = if rel.as_os_str().is_empty() {
                "AGENTS.md".to_string()
            } else {
                format!("{}/AGENTS.md", rel.display())
            };
            self.push(Message {
                role: Role::System,
                content: format!("Project guidance ({label}):\n\n{text}"),
                tool_calls: vec![],
                tool_call_id: None,
            });
            tracing::info!(agents = %label, "loaded project guidance");
        }
        for found in margaret_context::discover_project_skills(dir) {
            self.merge_skill(found, dir.components().count());
        }
    }

    /// The session store for this workspace (`~/.margaret/sessions/<key>`).
    fn store(&self) -> Option<SessionStore> {
        SessionStore::for_workspace(self.workspace())
    }

    /// Persist the live session (id + current history). No-op when there's no
    /// user turn yet, so empty sessions never hit disk.
    fn save_current(&self) {
        // Snapshot history + identity under one lock, then release before IO.
        let (messages, id, created) = {
            let conv = self.conversation.lock().unwrap();
            (
                conv.history.clone(),
                conv.session.id.clone(),
                conv.session.created,
            )
        };
        if !messages.iter().any(|m| matches!(m.role, Role::User)) {
            return;
        }
        let Some(store) = self.store() else { return };
        let title = messages
            .iter()
            .find(|m| matches!(m.role, Role::User))
            .map(|m| margaret_session::title_from(&m.content))
            .unwrap_or_default();
        let session = Session {
            id,
            title,
            created,
            updated: margaret_session::now_secs(),
            messages,
        };
        if let Err(err) = store.save(&session) {
            tracing::warn!(error = %err, "could not save session");
        }
    }

    /// Reset to a brand-new session: save the current one, then clear history and
    /// re-seed (system prompt + workspace context), with a fresh id.
    fn start_fresh(&self) {
        self.save_current();
        {
            let mut conv = self.conversation.lock().unwrap();
            conv.history.clear();
            conv.loaded_agents.clear();
            conv.session = SessionId::fresh();
        }
        self.push(Message {
            role: Role::System,
            content: SYSTEM_PROMPT.to_string(),
            tool_calls: vec![],
            tool_call_id: None,
        });
        self.seed_context();
    }

    /// Replace the transcript shown in the TUI (used by `/new` and `/resume`).
    async fn restore_transcript(&self, entries: Vec<session::TranscriptEntry>) {
        let _ = self
            .peer()
            .notify(
                methods::session::RESTORE,
                session::RestoreParams { entries },
            )
            .await;
    }

    /// Merge a discovered skill into the advertised list, deduped by name.
    /// Precedence: personal ([`PERSONAL_RANK`]) > deeper project > shallower
    /// project, so a closer skill overrides a more distant one. On a tie the
    /// existing entry is kept.
    fn merge_skill(&self, skill: Skill, rank: usize) {
        let mut skills = self.skills.lock().unwrap();
        match skills.iter().position(|r| r.skill.name == skill.name) {
            Some(i) if skills[i].rank >= rank => {} // keep the existing (higher) one
            Some(i) => skills[i] = RankedSkill { rank, skill },
            None => skills.push(RankedSkill { rank, skill }),
        }
    }

    /// Render the available tools for `/tools`.
    fn format_tools(&self) -> String {
        match self.registry.get() {
            Some(registry) if !registry.specs().is_empty() => {
                let mut out = String::from("available tools:\n");
                for spec in registry.specs() {
                    out.push_str(&format!(
                        "- {} [{:?}] — {}\n",
                        spec.name, spec.risk, spec.description
                    ));
                }
                out
            }
            _ => "no tools available".to_string(),
        }
    }

    /// Dispatch a `/`-stripped command (e.g. `command == "tools"`). Unknown
    /// commands report an error; none of these touch the model history.
    async fn run_command(&self, command: &str) {
        // Split off the command word so matching is exact — `/resume`, not any
        // `/resume…` prefix (e.g. a stray `/resumes` is "unknown", not a resume).
        let (head, rest) = match command.split_once(char::is_whitespace) {
            Some((head, rest)) => (head, rest.trim()),
            None => (command, ""),
        };
        match head {
            "tools" => self.emit(self.format_tools()).await,
            "help" => {
                self.emit(
                    "commands: /tools, /call <name> <json-args>, /plan, /build, \
                     /new, /sessions, /resume <n>",
                )
                .await
            }
            "plan" => {
                self.set_mode(Mode::Plan).await;
                self.emit("plan mode — describe the feature; I'll investigate and propose a plan")
                    .await;
            }
            "build" => {
                self.set_mode(Mode::Build).await;
                self.emit("build mode").await;
            }
            "new" => {
                self.start_fresh();
                self.restore_transcript(Vec::new()).await; // clear the TUI to a clean slate
            }
            "sessions" => self.emit(self.format_sessions()).await,
            "resume" => self.run_resume(rest).await,
            "call" => self.run_call(rest).await,
            _ => self.emit(format!("unknown command: /{command}")).await,
        }
    }

    /// Render this workspace's saved sessions for `/sessions`, newest first.
    fn format_sessions(&self) -> String {
        let Some(store) = self.store() else {
            return "no session storage available".to_string();
        };
        let sessions = store.list();
        if sessions.is_empty() {
            return "no saved sessions for this workspace".to_string();
        }
        let now = margaret_session::now_secs();
        let mut out = String::from("sessions (newest first) — `/resume <n>`:\n");
        for (i, s) in sessions.iter().enumerate() {
            let title = if s.title.is_empty() {
                "(untitled)"
            } else {
                &s.title
            };
            out.push_str(&format!(
                "{}. {}  · {}\n",
                i + 1,
                title,
                relative_time(now.saturating_sub(s.updated))
            ));
        }
        out
    }

    /// Handle `/resume <index|id>`: load the target session, replace history, and
    /// repaint the TUI transcript.
    async fn run_resume(&self, arg: &str) {
        if arg.is_empty() {
            self.emit("usage: /resume <n> (see /sessions)").await;
            return;
        }
        let Some(store) = self.store() else {
            self.emit("no session storage available").await;
            return;
        };
        let list = store.list();
        // Resolve `arg` as a 1-based index into the list, else as a session id.
        let id = match arg.parse::<usize>() {
            Ok(n) if n >= 1 && n <= list.len() => list[n - 1].id.clone(),
            _ if list.iter().any(|s| s.id == arg) => arg.to_string(),
            _ => {
                self.emit(format!("no such session: {arg} (see /sessions)"))
                    .await;
                return;
            }
        };
        let Some(loaded) = store.load(&id) else {
            self.emit(format!("could not load session {id}")).await;
            return;
        };

        // Persist the current session, then swap in the loaded one atomically.
        self.save_current();
        let entries = history_to_entries(&loaded.messages);
        {
            let mut conv = self.conversation.lock().unwrap();
            conv.history = loaded.messages;
            conv.loaded_agents.clear();
            conv.session = SessionId {
                id: loaded.id,
                created: loaded.created,
            };
        }
        self.restore_transcript(entries).await;
        let title = if loaded.title.is_empty() {
            "(untitled)".to_string()
        } else {
            loaded.title
        };
        self.emit(format!("resumed: {title}")).await;
    }

    /// Handle `/call <name> <json-args>`.
    async fn run_call(&self, rest: &str) {
        let (name, json) = match rest.split_once(char::is_whitespace) {
            Some((name, json)) => (name, json.trim()),
            None => (rest, ""),
        };
        if name.is_empty() {
            self.emit("usage: /call <name> <json-args>").await;
            return;
        }
        if serde_json::from_str::<serde_json::Value>(if json.is_empty() { "{}" } else { json })
            .is_err()
        {
            self.emit("invalid JSON arguments").await;
            return;
        }
        let (content, is_error) = self
            .invoke_tool(name, if json.is_empty() { "{}" } else { json })
            .await;
        if is_error {
            self.emit(format!("tool error:\n{content}")).await;
        } else {
            self.emit(content).await;
        }
    }
}

#[async_trait]
impl Handler for AgentHandler {
    async fn on_request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, RpcError> {
        match method {
            methods::session::INITIALIZE => {
                let params: session::InitializeParams = serde_json::from_value(params)?;
                margaret_protocol::check_protocol_version(&params.protocol_version)
                    .map_err(RpcError::invalid_params)?;
                tracing::info!(workspace = %params.workspace, model = %self.model, "session initializing");
                let _ = self.workspace.set(PathBuf::from(&params.workspace));

                let registry = ToolRegistry::launch().await;
                let _ = self.registry.set(registry);
                match LlmClient::launch(self.api_key.clone(), self.provider).await {
                    Ok(client) => {
                        let _ = self.llm.set(client);
                    }
                    Err(err) => tracing::error!(error = %err, "llm provider failed to start"),
                }
                self.push(Message {
                    role: Role::System,
                    content: SYSTEM_PROMPT.to_string(),
                    tool_calls: vec![],
                    tool_call_id: None,
                });
                // Seed workspace context: the root AGENTS.md and the root +
                // personal skill sets. Nested AGENTS.md / `.agents/skills` load
                // lazily via `discover_along` as the agent touches files.
                self.seed_context();

                let result = session::InitializeResult {
                    protocol_version: PROTOCOL_VERSION.to_string(),
                    server_info: PeerInfo {
                        name: "margaret-agent".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                    },
                };
                Ok(serde_json::to_value(result)?)
            }
            methods::session::PROMPT => {
                let params: session::PromptParams = serde_json::from_value(params)?;
                tracing::info!(text = %params.text, "prompt received");
                self.run_turn(&params.text).await;
                Ok(serde_json::to_value(session::PromptResult {})?)
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }

    async fn on_notification(&self, method: &str, params: serde_json::Value) {
        match method {
            methods::session::CANCEL => {
                tracing::info!("cancel requested");
                self.cancel.lock().unwrap().cancel();
            }
            methods::session::REWIND => {
                if let Ok(p) = serde_json::from_value::<session::RewindParams>(params) {
                    tracing::info!(user = p.user_message_index, "rewind requested");
                    let mut conv = self.conversation.lock().unwrap();
                    truncate_history_to_user(&mut conv.history, p.user_message_index);
                }
            }
            methods::session::SET_MODE => {
                if let Ok(p) = serde_json::from_value::<session::ModeParams>(params) {
                    self.set_mode(p.mode).await;
                }
            }
            _ => {}
        }
    }
}

/// Rebuild the displayable transcript from a conversation's messages, for the
/// TUI to repaint on resume. System messages (the seed + project guidance) are
/// dropped; assistant tool calls are paired with their `Tool` results into tool
/// blocks (a `present_plan` call becomes a plan block). Reasoning isn't persisted
/// and so isn't restored. Pure → unit-tested.
fn history_to_entries(messages: &[Message]) -> Vec<session::TranscriptEntry> {
    use session::TranscriptEntry;
    let mut entries = Vec::new();
    // tool_call_id → (tool name, arguments) from assistant turns, awaiting results.
    let mut pending: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    for message in messages {
        match message.role {
            Role::System => {}
            Role::User => entries.push(TranscriptEntry::User(message.content.clone())),
            Role::Assistant => {
                if !message.content.is_empty() {
                    entries.push(TranscriptEntry::Assistant(message.content.clone()));
                }
                for call in &message.tool_calls {
                    pending.insert(call.id.clone(), (call.name.clone(), call.arguments.clone()));
                }
            }
            Role::Tool => {
                let (tool, arguments) = message
                    .tool_call_id
                    .as_ref()
                    .and_then(|id| pending.remove(id))
                    .unwrap_or_else(|| ("tool".to_string(), String::new()));
                if tool == plan::PRESENT_PLAN_TOOL {
                    let plan = serde_json::from_str::<serde_json::Value>(&arguments)
                        .ok()
                        .and_then(|v| v.get("plan").and_then(|p| p.as_str().map(str::to_string)))
                        .unwrap_or_default();
                    entries.push(TranscriptEntry::Plan(plan));
                } else {
                    entries.push(TranscriptEntry::Tool {
                        tool,
                        arguments,
                        result: message.content.clone(),
                        is_error: false,
                    });
                }
            }
        }
    }
    entries
}

/// Drop the user turn at `user_index` (0-based over `Role::User` messages) and
/// everything after it, keeping the system prompt and all earlier turns. Pure,
/// so the index arithmetic is unit-testable.
fn truncate_history_to_user(history: &mut Vec<Message>, user_index: u32) {
    let mut seen = 0u32;
    let mut cut = None;
    for (i, message) in history.iter().enumerate() {
        if matches!(message.role, Role::User) {
            if seen == user_index {
                cut = Some(i);
                break;
            }
            seen += 1;
        }
    }
    if let Some(i) = cut {
        history.truncate(i);
    }
}

/// Argument names that, by convention, carry a filesystem path. Discovery keys
/// off this fixed set rather than guessing, so a non-path string (a search
/// `query`, a bash `command`) is never mistaken for a path. Every path-carrying
/// tool should name its argument one of these; the built-in tools all use
/// `path`. A tool that invents a different name simply won't trigger
/// nested-context discovery — add the name here if it should.
const PATH_ARG_KEYS: &[&str] = &["path", "file", "dir"];

/// Filesystem paths named in a tool call's top-level arguments (see
/// [`PATH_ARG_KEYS`]). Used to trigger AGENTS.md / skill discovery along
/// whatever the tool touched.
fn path_arguments(arguments: &str) -> Vec<PathBuf> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return Vec::new();
    };
    PATH_ARG_KEYS
        .iter()
        .filter_map(|key| value.get(key)?.as_str().map(PathBuf::from))
        .collect()
}

/// A coarse "N ago" label from an age in seconds, for the `/sessions` listing.
fn relative_time(age_secs: u64) -> String {
    match age_secs {
        s if s < 60 => "just now".to_string(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

/// A short, single-line preview of tool output for the transcript.
fn preview(text: &str) -> String {
    const MAX: usize = 200;
    let first_line = text.lines().next().unwrap_or_default();
    let mut preview: String = first_line.chars().take(MAX).collect();
    if first_line.chars().count() > MAX || text.lines().nth(1).is_some() {
        preview.push('…');
    }
    preview
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    // stdout is the protocol channel — every log line must go to stderr.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    tracing::info!("margaret-agent starting");

    let config = margaret_config::load();
    tracing::info!(model = %config.model, has_key = config.api_key.is_some(), "config loaded");

    let peer_cell = Arc::new(OnceLock::new());
    let handler = AgentHandler {
        peer: Arc::clone(&peer_cell),
        registry: Arc::new(OnceLock::new()),
        llm: Arc::new(OnceLock::new()),
        conversation: Arc::new(Mutex::new(Conversation {
            history: Vec::new(),
            loaded_agents: HashSet::new(),
            session: SessionId::fresh(),
        })),
        model: config.model,
        api_key: config.api_key,
        provider: config.provider,
        approval: config.approval,
        workspace: Arc::new(OnceLock::new()),
        skills: Arc::new(Mutex::new(Vec::new())),
        skill_shell: config.skill_shell,
        mode: Arc::new(Mutex::new(Mode::default())),
        cancel: Arc::new(Mutex::new(CancellationToken::new())),
        busy: Arc::new(AtomicBool::new(false)),
    };

    let (peer, driver) = connect(tokio::io::stdin(), tokio::io::stdout(), handler);
    peer_cell.set(peer).expect("peer cell set exactly once");

    driver.run().await?;
    tracing::info!("margaret-agent shutting down");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: Role, content: &str) -> Message {
        Message {
            role,
            content: content.to_string(),
            tool_calls: vec![],
            tool_call_id: None,
        }
    }

    #[test]
    fn rewind_drops_the_target_user_turn_and_everything_after() {
        // System, then two full turns (user → assistant → tool result).
        let mut history = vec![
            msg(Role::System, "sys"),
            msg(Role::User, "p0"),
            msg(Role::Assistant, "a0"),
            msg(Role::Tool, "t0"),
            msg(Role::User, "p1"),
            msg(Role::Assistant, "a1"),
        ];

        // Rewind to user turn 1 (`p1`): keep system + the whole first turn.
        truncate_history_to_user(&mut history, 1);
        assert_eq!(history.len(), 4);
        assert!(matches!(history.last().unwrap().role, Role::Tool));
        assert_eq!(history[1].content, "p0");

        // Rewind to user turn 0 (`p0`): only the system prompt remains.
        truncate_history_to_user(&mut history, 0);
        assert_eq!(history.len(), 1);
        assert!(matches!(history[0].role, Role::System));

        // Out-of-range index is a no-op.
        truncate_history_to_user(&mut history, 5);
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn path_arguments_picks_up_known_keys_only() {
        // Every allowlisted key is collected…
        assert_eq!(path_arguments(r#"{"path":"a"}"#), vec![PathBuf::from("a")]);
        assert_eq!(path_arguments(r#"{"file":"b"}"#), vec![PathBuf::from("b")]);
        assert_eq!(path_arguments(r#"{"dir":"c"}"#), vec![PathBuf::from("c")]);
        // …while a non-path string (search `query`, bash `command`) is ignored,
        // and the `path` alongside it is still found.
        assert_eq!(
            path_arguments(r#"{"query":"fn main","path":"src"}"#),
            vec![PathBuf::from("src")]
        );
        assert!(path_arguments(r#"{"command":"ls"}"#).is_empty());
        // Malformed or non-object args yield nothing rather than panicking.
        assert!(path_arguments("not json").is_empty());
        assert!(path_arguments("\"just a string\"").is_empty());
    }

    #[test]
    fn history_to_entries_rebuilds_the_transcript() {
        use margaret_protocol::llm::ToolCall;
        use session::TranscriptEntry;

        let history = vec![
            msg(Role::System, "seed"),     // dropped
            msg(Role::User, "list files"), // → User
            Message {
                role: Role::Assistant,
                content: "let me look".to_string(), // → Assistant
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "list_dir".into(),
                    arguments: r#"{"path":"."}"#.into(),
                }],
                tool_call_id: None,
            },
            Message {
                role: Role::Tool,
                content: "Cargo.toml".to_string(), // → Tool block (paired with c1)
                tool_calls: vec![],
                tool_call_id: Some("c1".into()),
            },
            msg(Role::Assistant, "done"), // → Assistant
        ];

        let entries = history_to_entries(&history);
        assert_eq!(entries.len(), 4, "system message is dropped");
        assert!(matches!(&entries[0], TranscriptEntry::User(t) if t == "list files"));
        assert!(matches!(&entries[1], TranscriptEntry::Assistant(t) if t == "let me look"));
        assert!(matches!(
            &entries[2],
            TranscriptEntry::Tool { tool, result, .. } if tool == "list_dir" && result == "Cargo.toml"
        ));
        assert!(matches!(&entries[3], TranscriptEntry::Assistant(t) if t == "done"));
    }

    #[test]
    fn history_to_entries_maps_present_plan_to_a_plan_block() {
        use margaret_protocol::llm::ToolCall;
        use session::TranscriptEntry;

        let history = vec![
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "p1".into(),
                    name: plan::PRESENT_PLAN_TOOL.into(),
                    arguments: r#"{"plan":"1. do it"}"#.into(),
                }],
                tool_call_id: None,
            },
            Message {
                role: Role::Tool,
                content: "Plan approved".to_string(),
                tool_calls: vec![],
                tool_call_id: Some("p1".into()),
            },
        ];
        let entries = history_to_entries(&history);
        assert!(matches!(entries.as_slice(), [TranscriptEntry::Plan(p)] if p == "1. do it"));
    }
}
