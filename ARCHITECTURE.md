# Margaret — Architecture

> A small, composable coding harness in Rust. Named for Margaret Hamilton.
>
> Status: **design draft v0.1**. This is a living document; revise as we build.

---

## 1. Goals & non-goals

**Goals**

- Learn Rust by building a real agentic coding harness.
- **Composition over monolith.** The system is a set of small, single-purpose
  processes wired together by a narrow, explicit protocol.
- **Process isolation.** Every major component (TUI, agent, LLM client, each
  tool group) is its own OS process. They communicate *only* over stdio using
  JSON-RPC 2.0. A crash or hang in one tool cannot corrupt the agent's memory.
- **Replaceable parts.** Any process can be swapped for another binary that
  speaks the same protocol (a different TUI, a different LLM backend, a tool
  written in another language). This is the same idea that makes LSP and MCP
  work.

**Non-goals (for v1)**

- Multi-user / networked operation. Everything is local, parent↔child pipes.
- Conversation persistence to disk (kept in memory in the agent; revisit later).
- Sandboxing of tool processes beyond OS defaults (revisit later).

---

## 2. Design principles

1. **One process, one job.** Each binary does a single thing well.
2. **The protocol is the contract.** Components share *types*, not code paths.
   The only shared library is the protocol/transport, plus thin helper crates.
3. **stdout is sacred.** In every child process, `stdout` carries *only*
   JSON-RPC frames. All human/debug output goes to `stderr` or a log file. The
   TUI is the one process that owns the real terminal.
4. **Schemas at the boundary.** Tool argument shapes are Rust structs that
   derive their JSON Schema, so the schema handed to the model and the
   deserializer that validates the call come from one source of truth.
5. **Make invalid states unrepresentable** where it's cheap (typed message
   enums, typed errors), pragmatic `serde_json::Value` where the payload is
   genuinely dynamic (tool arguments).

---

## 3. Process topology

The **TUI is the entrypoint** the user launches; it owns the terminal. It spawns
the **agent** as a child and talks to it over the child's stdin/stdout. The agent
in turn spawns and supervises the **llm** process and the **tool** processes.
This is the MCP/LSP model: a client launches a server and speaks over the pipe.

```
                       ┌───────────────────────────┐
   user's terminal ───▶│  margaret  (TUI, ratatui)  │   owns the real TTY
                       └─────────────┬─────────────┘
                                     │ stdio · JSON-RPC   "session" protocol
                                     ▼
                       ┌───────────────────────────┐
                       │      margaret-agent        │   the orchestration loop
                       └───┬──────────────────┬─────┘
            stdio·JSON-RPC │                  │ stdio·JSON-RPC  "tools" protocol
              "llm" proto  ▼                  ▼
              ┌──────────────────┐   ┌────────┴───────────────────────┐
              │   margaret-llm   │   │   margaret-tool-fs             │
              │ (llm crate →     │   │   margaret-tool-bash           │
              │  OpenRouter)     │   │   margaret-tool-search         │
              └──────────────────┘   └────────────────────────────────┘
```

- Every arrow is a bidirectional JSON-RPC channel over a pair of pipes.
- The agent is a **JSON-RPC server** toward the TUI and a **JSON-RPC client**
  toward each downstream process. (Each link is actually bidirectional — see
  §6, e.g. the agent calls *back* into the TUI to request approval.)
- Child `stderr` is captured by the parent and surfaced as logs (a TUI log pane
  / a file), never parsed as protocol.

---

## 4. Workspace layout

A single Cargo workspace. Libraries are the reusable spine; binaries are thin.

| Crate | Kind | Responsibility |
|---|---|---|
| `margaret-rpc` | lib | Generic, domain-agnostic JSON-RPC 2.0. The async `Peer` (framing, request/response correlation, notification dispatch, handlers) for concurrent processes, plus a sync `frame` layer (`read`/`write_*` over `std::io`) for processes that don't need a runtime. Knows nothing about Margaret. |
| `margaret-protocol` | lib | All Margaret message definitions: method names, param/result/notification structs, error codes, capability/version constants. Pure `serde` types, no logic. The shared contract. |
| `margaret-tool-core` | lib | The `Tool` trait + a `serve_tools(...)` runtime that turns a set of tools into a complete tool-server process (handles `initialize`/`tools/list`/`tools/call`). Plus `JsonSchema` helpers. |
| `margaret-config` | lib | Loads/validates config (model, API key, which tool servers to launch, workspace root, approval policy). |
| `margaret-context` | lib | Workspace context discovery: finds `AGENTS.md` files along a path, discovers Agent Skills (`SKILL.md`) under `.agents/skills/` and `~/.margaret/skills/`, parses their frontmatter, and renders a skill body (argument + `${SKILL_DIR}` substitution; `` !`cmd` `` splicing). Synchronous, no runtime; the agent runs the skill shell commands and feeds outputs back. |
| `margaret-session` | lib | Per-workspace session persistence: a `Session` (a `Vec<llm::Message>` + id/title/timestamps) saved as JSON under `~/.margaret/sessions/<workspace-key>/<id>.json`. `SessionStore` does save/load/list, keyed by the workspace's flattened path. Synchronous, no runtime; the agent drives it. |
| `margaret` | **bin** | The TUI (ratatui + crossterm), **fully synchronous** (no async runtime). Owns terminal, spawns + drives the agent, renders the session. Model–Update–View (Elm/TEA): `model` (state) · `message` (Msg + Command) · `update` (pure) · `view` (pure render) · `md` (Markdown → styled lines) · `theme` (colour palettes) · `runtime` (blocking reader threads → one `mpsc`, runs the loop, writes command frames). The prompt is a `ratatui-textarea` `TextArea` held in the model (multiline; Enter submits, Shift+Enter newlines via the kitty keyboard protocol enabled in `runtime`; the box grows vertically). |
| `margaret-agent` | **bin** | The brain: conversation state, the agent loop, supervises llm + tool processes, exposes the session protocol. |
| `margaret-llm` | **bin** | The LLM provider. Two selectable backends — `openrouter-rs` SDK (default; streams text **and reasoning**) or the generic `llm` crate. Exposes `llm/complete` (streaming). The only process that holds the API key / does network I/O. |
| `margaret-tool-fs` | **bin** | Tools: `read_file`, `write_file`, `edit_file`, `list_dir`. ~50 lines on top of `tool-core`. |
| `margaret-tool-bash` | **bin** | Tool: `run_bash`. |
| `margaret-tool-search` | **bin** | Tool: `search` (grep-like). |
| `margaret-llm-mock` | **bin** | Test-only scripted stand-in for `margaret-llm`; the agent uses it via `MARGARET_LLM_BIN` to test the loop offline. |
| `margaret-tool-crashy` | **bin** | Test-only tool server that can crash on demand; launched via `MARGARET_TOOL_SERVERS` to test supervision/restart. |
| `margaret-dev` | **bin** | Dev launcher (the workspace's `default-members`): `cargo run` builds it, then it rebuilds the **whole workspace** and execs the `margaret` TUI. Ensures the runtime-spawned agent/llm/tool binaries are fresh — they are resolved by path, not linked, so a plain `cargo run` would otherwise launch stale ones. |

**Why this split:** the only crates that contain real shared logic are `rpc`
and `tool-core`. `protocol` is just data. Everything else is a small leaf binary.
Adding a new tool group = a new ~50-line binary; adding a new frontend = a new
binary that speaks the session protocol. Nothing else changes.

---

## 5. Transport & framing

- **Framing: newline-delimited JSON (NDJSON / JSON Lines).** One JSON-RPC
  message per line; messages are serialized compact (no embedded newlines).
  Read with `tokio_util::codec::FramedRead` + `LinesCodec`.
  - *Alternative considered:* LSP-style `Content-Length` headers. More robust to
    payloads with newlines but more code. We pick NDJSON for v1 simplicity and
    can swap the codec inside `margaret-rpc` without touching any other crate.
- **Pipes:** parent spawns child with piped stdin/stdout (`tokio::process`).
  Parent writes to child stdin, reads child stdout. `stderr` is piped to the
  parent's log sink.
- `margaret-rpc` exposes a `Peer`:

```rust
// margaret-rpc (sketch)
let (peer, driver) = Peer::new(reader, writer, handler);
tokio::spawn(driver);                       // pumps the connection

let res: Value = peer.request("tools/list", params).await?;  // typed wrappers live in callers
peer.notify("session/messageDelta", delta).await?;
```

The `handler` is how a process answers *inbound* requests/notifications. Both
sides of every link can initiate — JSON-RPC is symmetric here.

**Disconnect handling.** When the driver hits EOF or an I/O error, it fails
every in-flight request with a "connection closed" error before exiting, so a
caller awaiting `request(...)` fails fast instead of hanging when the peer dies.
This is what lets the agent treat a dead tool server as a recoverable tool error
(and restart it) rather than deadlocking the turn.

**Dispatch ordering.** The connection driver processes inbound frames in wire
order. Notifications are delivered to the handler **inline** (awaited before the
next frame), so streamed sequences like `session/messageDelta` arrive in order.
Requests are **spawned**, so a slow request handler cannot stall the connection.
A handler that needs to call *back* (e.g. the agent streaming deltas while
serving `session/prompt`) holds its own `Peer`, set immediately after `connect`
via a shared cell.

---

## 6. The protocol (`margaret-protocol`)

JSON-RPC 2.0. Three method namespaces, one shared `initialize` handshake on
every link (version + capability negotiation, mirroring LSP/MCP).

### 6.0 Handshake (every link)
- `initialize` → `{ protocolVersion, serverInfo, capabilities }`. Mismatched
  `protocolVersion` ⇒ hard error, refuse to proceed. **Enforced both
  directions:** the responder validates the caller's version on the inbound
  `initialize` params (and replies with a JSON-RPC *invalid params* error on
  skew); the caller validates the responder's version in the returned result
  before sending any real traffic. Both sides go through one helper,
  `margaret_protocol::check_protocol_version`.

### 6.1 `session/*` — TUI ↔ agent

| Direction | Method | Kind | Payload |
|---|---|---|---|
| TUI→agent | `session/initialize` | request | `{ protocolVersion, clientInfo, workspace }` |
| TUI→agent | `session/prompt` | request | `{ text }` — user turn; resolves at turn end |
| TUI→agent | `session/cancel` | notification | cancel the in-flight turn |
| TUI→agent | `session/rewind` | notification | `{ userMessageIndex }` — drop history from a turn on (retry) |
| agent→TUI | `session/messageDelta` | notification | streamed assistant tokens |
| agent→TUI | `session/reasoningDelta` | notification | streamed model reasoning (its own block) |
| agent→TUI | `session/toolCall` | notification | `{ tool, arguments }` — opens a tool block |
| agent→TUI | `session/toolResult` | notification | `{ content, isError }` — closes the block with a preview |
| agent→TUI | `session/requestApproval` | **request** | `{ tool, arguments, risk }` → `{ approved }` |
| agent→TUI | `session/requestInput` | **request** | `{ question, format, options }` → `{ answer }` |
| TUI→agent | `session/setMode` | notification | `{ mode }` — switch plan / build (Tab, `/plan`, `/build`) |
| agent→TUI | `session/modeChanged` | notification | `{ mode }` — mode now in effect (e.g. on plan approval) |
| agent→TUI | `session/requestPlanReview` | **request** | `{ plan }` → `{ approved, feedback }` |
| agent→TUI | `session/restore` | notification | `{ entries }` — replace the transcript (`/new`, `/resume`) |
| agent→TUI | `session/turnComplete` | notification | end of turn |

`requestApproval` is the key bidirectional case: the agent pauses and asks the
TUI (the human) before running a side-effecting tool, per policy (§8).
`requestInput` is the same shape, raised by the built-in `ask` tool (§8): the
agent puts a question to the user and blocks for the answer. `format` is one of
`text` (free-form), `confirm` (yes/no), `select` (one of `options`), or
`multiselect` (any subset of `options`); the TUI renders the matching modal at
the bottom and returns the typed text, the chosen option, `"yes"`/`"no"`, or the
comma-joined choices (empty if the user dismisses with Esc).

**Modes (plan / build).** The session has a `Mode` (`build` default | `plan`),
authoritative on the agent. The TUI toggles it (Tab, or `/plan`/`/build`) via
`setMode`; the agent applies it, steers the model with a transition system
message, and **removes mutating/dangerous tools from the manifest** so plan mode
only ever offers read-only tools plus the built-ins (`decide` still refuses any
mutating call that slips through), while advertising the `present_plan` built-in
(§8). When the model calls `present_plan`, the agent
raises `requestPlanReview`; the TUI shows the plan (its own block) with
**approve / request-changes / keep-planning**. On approve the agent saves
`PLAN.md`, flips to build mode (emitting `modeChanged`), and the loop continues —
now implementing, with per-tool approval back in force. On a change request the
feedback returns as the tool result so the model revises and re-presents.

**Sessions (per workspace).** The conversation is the agent's `Vec<llm::Message>`;
`margaret-session` persists it (with id/title/timestamps) as JSON under
`~/.margaret/sessions/<workspace-key>/`, keyed by the workspace path. The agent
auto-saves after every real turn and exposes slash commands (`/new`, `/sessions`,
`/resume <n|id>`) handled in `run_command` like `/tools`. `/new` starts a fresh
seeded session; `/resume` replaces the history with a loaded one. Either way the
agent rebuilds the displayable transcript from the messages and sends it via
`session/restore { entries: [TranscriptEntry] }` (User / Assistant / Tool / Plan),
which the TUI renders wholesale — the agent's message history is the single source
of truth (reasoning blocks, being ephemeral, aren't restored).

**Tool activity is its own block.** Rather than inlining tool calls into the
assistant's text, the agent emits a `session/toolCall` (then a `session/toolResult`)
notification per call. The TUI renders each as a distinct, gray block —
`⚙ tool(args)` then an indented `↳ preview` (red on error) — and starts a fresh
assistant block for any prose that follows, so streamed text and tool activity
never run together. Denied calls still emit the pair (the result carries the
denial reason). This is why the agent loop interleaves cleanly even when the
model talks, calls a tool, then talks again. Assistant blocks are rendered as
**Markdown** (CommonMark + GFM) by the TUI's `md` module: headings/bold/italic,
inline code and fenced code blocks (a dark band), lists, blockquotes, and
aligned tables. Parsing is done at render time (lenient, so partial streamed
Markdown still renders), keeping the model plain text.

**Reasoning is its own block.** When the provider streams chain-of-thought
(the OpenRouter SDK backend, §9), the agent forwards it as `session/reasoningDelta`
and the TUI accumulates it into a dimmed, italic block (a `···` label) that
precedes the answer — a fresh assistant block opens for the answer that follows.
Reasoning is plain text, not Markdown, and is never selectable for retry.

**Retry / rewind.** ↑/↓ in the TUI (Shift optional — terminals are inconsistent
about reporting it on arrows) or a **double-click** selects an earlier user
prompt (highlighted); Enter loads it back into the input, truncates the
transcript from that point, and sends `session/rewind { userMessageIndex }` so
the agent drops its history from that turn onward — keeping both sides in step,
so the edited resubmission is a real retry, not a continuation. The index counts
only *real prompts*: any `/`-prefixed input is a command (handled without
entering history on the agent, skipped by selection in the TUI), so the two
counts always agree. Click resolution (cell → message) needs the scroll offset
and layout, which only the runtime knows, so it maps the click to an entry index
and hands `update` a semantic `SelectEntry` — keeping `update` geometry-free.

**Not yet implemented.** A `session/status` (`idle | thinking | calling-tool`)
notification and a `session/shutdown` request for graceful teardown are planned
but not wired. Today teardown is by pipe close (see §10): the TUI kills the
agent, whose child pipes close, so everything shuts down without a handshake.

### 6.2 `llm/*` — agent ↔ llm

| Method | Kind | Payload |
|---|---|---|
| `llm/complete` | request | `{ model, messages, tools: [schema], stream: true }` → final `{ message, tool_calls, usage }` |
| `llm/delta` | notification | `{ stream_id, text }` — streamed answer text during a `complete` |
| `llm/reasoningDelta` | notification | `{ stream_id, text }` — streamed reasoning during a `complete` |
| `llm/listModels` | request | available OpenRouter models (optional, v1.1) |

Streaming model: agent sends `llm/complete` with an id; llm emits `llm/delta`
notifications tagged with that id while the request is in flight; the request
resolves with the assembled final message + any tool calls + token usage.

**Current build:** `llm/complete` carries a `stream_id`; `margaret-llm` streams
the model's text as `llm/delta { stream_id, text }` and — on the OpenRouter SDK
backend — its reasoning as `llm/reasoningDelta { stream_id, text }`, resolving
the request with the assembled `{ content, tool_calls, usage }`. The agent
forwards text deltas to the TUI as `session/messageDelta` and reasoning deltas
as `session/reasoningDelta` (a separate block); it falls back to emitting
`content` once if a provider returns it without streaming. (`llm/listModels` is
still unimplemented.)

### 6.3 `tools/*` — agent ↔ tool server (MCP-shaped)

| Method | Kind | Payload |
|---|---|---|
| `tools/list` | request | → `[{ name, description, input_schema, risk }]` |
| `tools/call` | request | `{ name, arguments }` → `{ content, is_error }` |

`risk` ∈ `{ read_only, mutating, dangerous }` drives the approval policy.

---

## 7. The agent loop

```
on session/initialize(workspace):
    history.push(system(SYSTEM_PROMPT))
    seed_context(workspace)                           # root AGENTS.md + root/personal skills

on session/prompt(text):
    history.push(user(text))
    loop (bounded by MAX_STEPS):
        resp = llm.complete(model, system + history, schemas + ask + skill? + present_plan?)
              ──streaming──▶ forward each llm/delta as session/messageDelta
        history.push(assistant(resp.message, resp.tool_calls))
        if resp.tool_calls is empty:
            break                          # final answer reached
        for call in resp.tool_calls:
            if mode == plan and call mutates:            # read-only until approved
                history.push(tool_result(call.id, "plan mode: read-only…")); continue
            action = policy.action_for(registry.risk(call.name))   # built-ins ⇒ auto
            if action == prompt and not await session/requestApproval(call):
                history.push(tool_result(call.id, "denied by user")); continue
            if action == deny:
                history.push(tool_result(call.id, "denied by policy")); continue
            emit session/toolCall(call)                  # opens a distinct block
            result = match call.name:
                "ask"          → await session/requestInput(...)       # built-in (§8)
                "skill"        → render <name>'s SKILL.md into context # built-in (§8)
                "present_plan" → await session/requestPlanReview;      # built-in (§8)
                                 on approve: write PLAN.md, set_mode(build)
                _              → registry.route(call.name).call(args)  # tools/call
            emit session/toolResult(preview(result))     # closes it (red on error)
            history.push(tool_result(call.id, result))
            if call had a `path` arg: discover_along(path)  # nested AGENTS.md / skills
    emit session/turnComplete
```

- **Cancellation:** a `tokio_util::sync::CancellationToken` per turn (replaced
  at each turn start). On `session/cancel` it is tripped; the loop races it
  against the in-flight `llm/complete` (`tokio::select!`, biased) so a long
  completion is dropped at once, and re-checks the token before each tool call
  and before each completion. Either way the turn stops and `turnComplete` is
  sent.
- **Built-in `ask`:** a tool call named `ask` is not routed to a server; the
  agent handles it inline, asking the user via `session/requestInput` and feeding
  the answer back as the tool result (§8).
- **Plan mode:** while in `plan` mode the agent advertises only read-only tools
  (mutating/dangerous ones are dropped from the manifest, and denied if attempted)
  and offers the `present_plan` built-in;
  approving a presented plan writes `PLAN.md`, switches to `build`, and the loop
  keeps running to implement it (§6.1, §8).
- **Workspace context (AGENTS.md + skills):** at `session/initialize` the agent
  loads the root `AGENTS.md` (a second system message) and discovers skills (root
  `.agents/skills` + personal `~/.margaret/skills`). Thereafter, whenever a tool
  call carries a `path`, the agent walks the root→path directory chain and loads
  any not-yet-seen nested `AGENTS.md` (into history) and `.agents/skills`
  (advertised via the `skill` tool) — so deeper guidance and skills surface as
  the agent navigates. See `margaret-context` and §8.
- **Sessions:** after each real turn the agent auto-saves the conversation to
  `~/.margaret/sessions/<workspace-key>/<id>.json` (`margaret-session`); `/new`
  re-seeds a fresh session and `/resume <n>` swaps in a saved one, each repainting
  the TUI via `session/restore` (§6.1).
- **History** lives in the agent; it is persisted per workspace (above) and can
  be resumed across runs.

---

## 8. Tool model (`margaret-tool-core`)

Each tool is a small type implementing one trait; a tool-server binary just
registers its tools and calls the runtime.

```rust
// margaret-tool-core (sketch)
#[async_trait::async_trait]              // until dyn async traits land ergonomically
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn risk(&self) -> Risk;                          // ReadOnly | Mutating | Dangerous
    fn input_schema(&self) -> serde_json::Value;     // built via input_schema::<Args>()
    async fn call(&self, args: serde_json::Value) -> anyhow::Result<String>;  // Err ⇒ is_error
}

// `server_name` identifies the server in the initialize handshake.
pub async fn serve_tools(server_name: &str, tools: Vec<Box<dyn Tool>>) -> anyhow::Result<()> { /* rpc loop */ }
```

```rust
// margaret-tool-fs/src/main.rs (essentially the whole binary)
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    serve_tools("margaret-tool-fs", vec![
        Box::new(ReadFile), Box::new(WriteFile),
        Box::new(EditFile), Box::new(ListDir),
    ]).await
}
```

A tool's `call` returns `anyhow::Result<String>`; `serve_tools` maps `Err` to a
`CallResult { is_error: true }` — a successful RPC carrying a failure the model
can read — never a transport error.

- **Schema source of truth:** each tool's argument struct derives
  `serde::Deserialize` + `schemars::JsonSchema`. `input_schema()` returns the
  generated schema (handed to the model); `call()` deserializes the same struct
  (validates the model's output). One definition, both uses.
- **Name routing & collisions:** at startup the agent calls `tools/list` on every
  tool server and builds `name → server` map. On a duplicate tool name across
  servers, fail fast with a clear error (or namespace as `<server>.<tool>`).
- **Approval policy** (config-driven): `read_only` auto-approved; `mutating` and
  `dangerous` go through `session/requestApproval` unless the user has set
  auto-approve. The risk level travels in the tool manifest, so policy is data,
  not code.
- **The `ask` built-in** is the exception to "every tool is a server". A tool
  server is an isolated child that can only *answer* `tools/call` — it has no
  channel to the user. `ask` needs one, so it lives **in the agent**
  (`margaret-agent/src/ask.rs`): the agent advertises it in the manifest
  (`tool_defs()` appends it to the servers' tools), and when the model calls it
  the agent intercepts the call rather than routing it, asking the user over
  `session/requestInput` (§6.1) — the same agent→TUI request channel as
  approvals. It is never gated by the approval policy (it *is* the user
  interaction; it has no `risk` in the registry, so the policy resolves to auto)
  and is rendered with the usual `toolCall`/`toolResult` blocks. Making it a real
  server would mean inverting the tool protocol (server→agent requests) — a much
  larger change for no benefit.
- **The `skill` built-in** implements the model-invoked half of the Agent Skills
  spec (`margaret-agent/src/skill.rs`, discovery in `margaret-context`). Skills
  live under `<dir>/.agents/skills/<name>/SKILL.md` (project) and
  `~/.margaret/skills/<name>/SKILL.md` (personal); each has YAML frontmatter
  (`description` recommended, `name` defaults to the dir name,
  `disable-model-invocation` hides it). **Progressive disclosure:** only
  name+description ride in the `skill` tool's description; the body loads only
  when the model calls `skill(name, arguments?)`, at which point the agent renders
  it — running `` !`cmd` `` shell-injection (cwd = workspace; **off by default
  and ungated by the approval policy**, so opt in via config `[skills] shell =
  true` or `MARGARET_SKILL_SHELL=1`) and substituting `$ARGUMENTS`/`$N` and
  `${SKILL_DIR}` — and returns it as the tool
  result, so it enters context. The `skill` tool is advertised only when ≥1
  model-invocable skill is known; the set grows as the agent navigates (see §7).
  Name clashes resolve by precedence: personal > closer-project > farther-project.
- **The `present_plan` built-in** (`margaret-agent/src/plan.rs`) is the plan-mode
  gate, advertised only while in `plan` mode (§6.1). The model calls
  `present_plan(plan)` when its read-only investigation is done; the agent raises
  `session/requestPlanReview`, and on approval saves `PLAN.md`, switches to build
  mode, and returns "implement it now" so the same loop continues building.
  Never gated by the approval policy (it *is* the review).

---

## 9. LLM integration (`margaret-llm`)

- The *only* process that reads the API key and touches the network — isolation
  by design. It translates `llm/complete` ⇄ a provider call (tool/function
  calling + streaming deltas) and resolves with `{ content, tool_calls, usage }`.
- **Two backends, selected by config** (`provider`, injected as
  `MARGARET_LLM_PROVIDER`):
  - **`openrouter`** (default) — the [`openrouter-rs`] SDK. Streams answer text
    (`llm/delta`) **and reasoning** (`llm/reasoningDelta`), the latter enabled
    with `enable_reasoning()`. This is the backend that lights up reasoning
    blocks (the generic crate can't — see below).
  - **`llm`** — the generic [`llm`] crate (OpenRouter backend). Streams text +
    tool calls via `chat_stream_with_tools`, but **no reasoning**: at 1.3.8 its
    OpenRouter path doesn't deserialize the `reasoning` field, so chain-of-thought
    is unavailable there. Kept as an alternative / for future non-OpenRouter
    providers.
- The split is internal to this binary: `main` dispatches on the backend;
  `convert` holds the `llm`-crate mapping, `openrouter` the SDK mapping. The
  protocol, agent, TUI, and tools are untouched by the choice.
- **Reasoning never leaks into the answer.** The SDK separates `delta.reasoning`
  (→ `llm/reasoningDelta`) from `delta.content` (→ `llm/delta`), but some upstream
  providers *also* echo chain-of-thought into the content stream — and OpenRouter
  routes per request, so it's intermittent. The `openrouter` backend guards
  against both forms it takes:
  - **Untagged mirroring** (the common case): the provider streams the same text
    on the content channel that it streams as reasoning, one chunk at a time
    (content delta immediately before the identical reasoning delta). `Dedup`
    holds each content delta one event and drops it if the next event is an
    identical reasoning delta; otherwise it flushes as answer.
  - **`<think>…</think>` wrapping:** `ThinkFilter` strips those spans from the
    content stream (robust to tags split across chunks), routing the inner text
    to the reasoning block only if no native reasoning was seen.

---

## 10. Concurrency, lifecycle & errors

- **Runtime — async only where it earns it.** `tokio` is used by the processes
  with genuine concurrency: the **agent** (multiplexes TUI + llm + N tools,
  streams, cancels, supervises) and the **llm** (async HTTP + streaming). Both
  run on a **`current_thread`** runtime — one thread, cooperative tasks — not a
  per-core worker pool. Everything else is plain synchronous code: the **TUI**
  (single Elm loop thread + three blocking reader threads → one `mpsc`), the
  **tool servers** (one read→handle→write loop), and `config`/`protocol`. The
  sync side uses `margaret-rpc`'s `frame` helpers; the async side uses its
  `Peer`. Both speak the same wire format, so they interoperate over a pipe.
- **TUI scroll & mouse.** The input reader thread handles keyboard **and mouse**
  events and turns wheel notches into scroll messages and left clicks into
  `Click` messages. Mouse capture is enabled with **button + SGR reporting only**
  (`?1000h`/`?1006h`) — not motion tracking — so moving the mouse doesn't spin
  the reader; it's disabled on exit. Transcript scroll is an offset *up from the
  bottom* held in the model (`0` follows the latest): `update` adjusts it purely
  (wheel / PageUp / PageDown / Home / End), the `view` turns it into a render
  offset, and the runtime — which alone knows the viewport — clamps it to the
  content height each frame so a down-press never "sticks". This is why `view`
  exposes `layout`, `transcript_lines`, and `entry_at_click`: the runtime reuses
  them to measure scroll and to resolve a click to the message under it.
- **Process discovery:** the agent resolves sibling binaries relative to its own
  executable (`std::env::current_exe`) for dev, overridable via config — so a
  built workspace "just runs" from `target/`.
- **Supervision:** the agent spawns llm + tool processes at `session/initialize`
  and handshakes each via `initialize`. **Tool servers are supervised:** a
  per-server task awaits the child and, on exit, respawns it (after a short
  backoff) and swaps the new `Peer` into the routing table behind a `Mutex`, so
  tool names keep resolving — in-flight calls during the gap fail as tool errors
  the model can retry. The **llm** process is not yet auto-restarted: a failure
  surfaces as an error on the next completion. The TUI kills the agent on exit;
  agent→child pipes close on exit, so children shut down on their own.
- **Shutdown:** teardown is by **pipe close**, not a handshake (yet). On exit
  the TUI restores the terminal and kills the agent; the agent's child pipes
  close, and each child (spawned `kill_on_drop`) exits on EOF. A graceful
  `session/shutdown` request (drain in-flight work, ack, then exit) is planned
  (§6.1) but not implemented.
- **Errors:** per-crate typed errors with `thiserror`; map to JSON-RPC error
  objects at the boundary; `anyhow` only in `main`. Tool failures are *values*
  (`is_error: true`), not transport errors — the model sees them and can react.
- **No `unsafe`:** the workspace forbids it (`[workspace.lints.rust]
  unsafe_code = "forbid"`, inherited by every crate via `[lints] workspace =
  true`). `forbid` can't be locally overridden. Safety here comes from process
  isolation, not raw pointers.
- **Logging:** `tracing` + `tracing-subscriber` writing to **stderr** (free,
  since stdout is the protocol). The agent's children (tool servers, llm)
  inherit its stderr, so all logs converge on the agent's stderr; the TUI pipes
  that, tees it to `margaret-agent.log`, and shows the tail in a toggleable log
  pane (Ctrl+L).

---

## 11. Configuration (`margaret-config`)

Layered, lowest → highest precedence:

1. **home config** — `~/.config/margaret/config.toml` (honoured on every
   platform), plus the OS-native config dir (macOS: `~/Library/Application
   Support/margaret/config.toml`) and `XDG_CONFIG_HOME`. The right place for the
   secret API key.
2. **project file** — `./margaret.toml` in the working directory (gitignored).
3. **environment** — `OPENROUTER_API_KEY`, `MARGARET_MODEL`, `MARGARET_THEME`,
   `MARGARET_LLM_PROVIDER`, `MARGARET_SKILL_SHELL`.

Each TOML layer is parsed into an optional-fields struct and overlaid, so a
missing field falls through to the lower layer. The layering logic is a pure
function (`resolve`) for testability; `load()` wires it to the real env/FS.

**Current keys** (see `margaret.example.toml`):

```toml
api_key = "sk-or-..."          # OpenRouter key — keep in the home config
model   = "openai/gpt-4o-mini" # default if unset
theme    = "light"             # "light" (default) | "dark"
provider = "openrouter"        # "openrouter" (default, SDK + reasoning) | "llm"

[approval]                     # per-risk: "auto" | "prompt" | "deny"
read_only = "auto"             # defaults: read-only auto, the rest prompt
mutating  = "prompt"
dangerous = "prompt"

[skills]                       # Agent Skills
shell = false                  # allow skill `!`cmd`` shell-injection (default off)
```

The agent maps each tool's `risk` (from its `tools/list` manifest) to an action.
`prompt` triggers a `session/requestApproval` round-trip to the TUI; `deny`
feeds a policy-denial back to the model without running the tool.

The **agent** loads config and injects `api_key` into the `margaret-llm`
child's environment as `OPENROUTER_API_KEY`, so the llm process stays a pure
env consumer. Future layers (explicit `[[tool_server]]` lists, `workspace`) slot
into the same struct without changing the loader's shape.

**Theme & write-back.** `theme` is a TUI-only concern (the agent ignores it), so
the TUI reads it from the same layered config. The `/theme light|dark` command
(handled in the TUI, not sent to the agent) switches the live palette and calls
`margaret_config::save_theme`, which **merges** the key into the highest-
precedence existing home config file (creating `~/.config/margaret/config.toml`
if none exists), preserving `api_key`/`model`/`[approval]`. Palettes are
Catppuccin Latte (light) / Mocha (dark); the `ThemeKind` enum lives in `config`,
the ratatui colour table in the TUI's `theme` module.

---

## 12. Testing strategy

- `margaret-protocol`: serde round-trip tests for every message type.
- `margaret-rpc`: drive a `Peer` over an in-memory duplex (`tokio::io::duplex`);
  test request/response correlation, notifications, error mapping, cancellation.
- Tools: each tool's `call()` is a plain async fn — unit-test directly, no IPC.
- **Integration:** spawn the real binaries, run a scripted session against a
  *mock* `margaret-llm` (a binary that replays canned `llm/complete` responses,
  including tool calls) so the loop is tested without network or spend.
  **Implemented** as the `margaret-llm-mock` crate; the agent points at it via
  `MARGARET_LLM_BIN`. `crates/margaret-agent/tests/echo.rs` uses it to test the
  full loop (model → tool call → result → final answer) and cancellation, all
  offline (no API key; HOME/XDG redirected so no real config leaks in).

---

## 13. Dependencies (add latest via `cargo add`)

`tokio`, `tokio-util` (codecs), `serde`, `serde_json`, `schemars`, `thiserror`,
`anyhow`, `tracing`, `tracing-subscriber`, `clap` (bin args), `ratatui`,
`crossterm`, `async-trait`, `markdown` (TUI: render assistant Markdown),
`ratatui-textarea` (TUI: the multiline prompt editor — the ratatui-org fork of
`tui-textarea`, the only one tracking ratatui 0.30), `serde_yml`
(skill frontmatter), `dirs`, `toml`, `llm` and `openrouter-rs` (the two LLM
backends). Keep `cargo fmt` + `cargo clippy`
clean as a CI/pre-commit gate. The workspace also **forbids `unsafe`**
(`[workspace.lints.rust] unsafe_code = "forbid"`).

---

## 14. Milestones

See [AGENTS.md](./AGENTS.md) for the milestone roadmap and contributor workflow.
