# Margaret — Agent & Contributor Guide

Working guide for anyone (human or AI) building on Margaret. Read
[ARCHITECTURE.md](./ARCHITECTURE.md) first — it is the source of truth for the
system design. This file covers the roadmap and the day-to-day workflow.

---

## Keep the architecture in sync

> **Whenever you change something that affects the design, update
> [ARCHITECTURE.md](./ARCHITECTURE.md) in the same change.**

Treat the architecture doc as part of the code, not documentation that trails
behind it. In particular, update it when you:

- add, remove, rename, or re-scope a crate (§4 Workspace layout);
- add, remove, or change a JSON-RPC method, notification, or payload
  (§6 The protocol);
- change the process topology or who spawns/supervises whom (§3, §10);
- change the transport/framing, config schema, or approval policy (§5, §8, §11);
- make any decision that contradicts what the document currently states.

If a change makes a section wrong, fix the section. A stale architecture doc is
a bug.

---

## Milestones

1. ✅ **M0 — Skeleton.** Workspace, `margaret-rpc` + `margaret-protocol`, an
   `initialize` handshake over `tokio::io::duplex`. Round-trip test green.
2. ✅ **M1 — Echo loop.** `margaret` (TUI) ↔ `margaret-agent`: type a prompt, agent
   echoes via `session/messageDelta`. No LLM yet. Proves the session protocol +
   terminal ownership.
3. ✅ **M2 — Tools.** `margaret-tool-core` + `margaret-tool-fs`; agent spawns
   tool servers, does `tools/list`/`tools/call`, routes by tool name. The TUI
   drives it via `/tools` and `/call <name> <json>` (no LLM yet). Proves the
   tool protocol + schema generation + routing.
4. ✅ **M3 — LLM.** `margaret-llm` over OpenRouter (the `llm` crate); the agent
   runs the real loop (model → tool calls → results → model). Tools: fs, bash,
   search. (Token streaming added in M4.)
5. ✅ **M4 — Polish.**
   - ✅ **Mock-llm integration test.** `margaret-llm-mock` (a scripted provider)
     lets the full agent loop be tested offline; the agent finds it via
     `MARGARET_LLM_BIN`.
   - ✅ **Cancellation.** `session/cancel` (Esc in the TUI while working) trips a
     per-turn token; the agent aborts the in-flight completion and stops.
   - ✅ **Approval flow.** `session/requestApproval` gates tool calls per the
     config `[approval]` policy (per-risk `auto`/`prompt`/`deny`); the TUI shows
     a y/n banner. Defaults: read-only auto, mutating/dangerous prompt.
   - ✅ **True token streaming.** `llm/complete` carries a `stream_id`; the
     provider emits `llm/delta` chunks which the agent forwards to the TUI as
     `session/messageDelta` live. Falls back to one-shot content if a provider
     doesn't stream.
   - ✅ **Log pane.** The TUI pipes the agent's stderr (which the tool servers
     and llm inherit), tees it to `margaret-agent.log`, and shows the tail in a
     toggleable pane (Ctrl+L).
   - ✅ **Tool-server supervision/restart.** Each tool server is supervised; on
     exit it is respawned and its peer swapped in the routing table (tool names
     keep resolving). The server list is overridable via `MARGARET_TOOL_SERVERS`.

---

## Running

`cargo run` launches the TUI. It goes through the `margaret-dev` launcher
(the workspace `default-members`), which **rebuilds the whole workspace first**,
then execs the TUI — because the agent, llm, and tool servers are spawned by path
at runtime, not linked, so a plain build of the TUI alone would leave them stale.
(That gotcha is why a bare `cargo build`/`cargo run` of one crate never refreshed
them; the launcher fixes it for the run path. For build/test/clippy, still pass
`--workspace`.) The agent needs an OpenRouter API key. Configure it (highest
precedence wins):

1. **Home config** (recommended for the secret) — `~/.config/margaret/config.toml`
   (works on every platform; the OS-native dir, e.g. macOS
   `~/Library/Application Support/margaret/config.toml`, and `XDG_CONFIG_HOME`
   are also honoured).
2. **Project file** — `./margaret.toml` (gitignored; good for `model`).
3. **Env vars** — `OPENROUTER_API_KEY`, `MARGARET_MODEL`, `MARGARET_THEME`.

See `margaret.example.toml` for the format. Keys: `api_key`, `model` (default
`openai/gpt-4o-mini`), `theme` (`light` default / `dark`), `provider`
(`openrouter` default — `openrouter-rs` SDK with streamed reasoning — or `llm`),
and an `[approval]` table (per-risk `auto`/`prompt`/`deny`). Without a key,
prompts return a clean error; `/tools` and `/call` still work offline.

**Workspace context (AGENTS.md + skills).** The agent auto-reads the workspace's
`AGENTS.md` at startup and treats it as project guidance, and loads nested
`AGENTS.md` files as it touches paths under them. It also discovers **Agent
Skills** — `SKILL.md` files under `<dir>/.agents/skills/<name>/` (project) and
`~/.margaret/skills/<name>/` (personal) — and exposes them to the model via a
built-in `skill` tool (only the name + description are in context until the model
loads one). A skill body may use `$ARGUMENTS`/`${SKILL_DIR}` and `` !`cmd` ``
shell-injection (run with the workspace as cwd). That injection runs arbitrary
shell ungated by the approval policy, so it is **off by default** — opt in with
`[skills] shell = true` in config or `MARGARET_SKILL_SHELL=1`. Note: running
Margaret inside this repo will pick up **this very file** as project guidance.

**Plan mode.** Press **Tab** (or type `/plan`) to switch into plan mode — the
input banner shows `PLAN`. Margaret then investigates read-only (no edits or
shell) and proposes a step-by-step plan, shown as its own block, with a prompt:
**[a]pprove · [r]equest changes · Esc keep planning**. Requesting changes lets
you type feedback; the agent revises and re-presents — repeat until you approve.
On approval it writes **`PLAN.md`**, flips to `BUILD` (Tab or `/build` also
toggle), and starts implementing — with the usual per-tool `y`/`n` approvals
still in force for mutating/dangerous tools.

In the TUI: mutating/dangerous tools prompt for approval (`y`/`n`); the model
can also call the built-in **`ask`** tool to put a question to you — a modal
appears at the bottom whose shape follows the tool's `format`: `text` (type an
answer, Enter to send), `confirm` (`y`/`n`), `select` (↑/↓ then Enter), or
`multiselect` (↑/↓, Space to toggle, Enter to confirm); Esc dismisses any
question with an empty answer. Esc cancels an in-flight turn (or quits when
idle); Ctrl+C always quits; Ctrl+L toggles the log pane.

**The prompt is a full multiline editor** (`ratatui-textarea`): **Enter** sends,
**Shift+Enter** (or Alt+Enter) inserts a newline, and the box **grows
vertically** as you type (capped, then scrolls). Telling Shift+Enter apart from
Enter needs the kitty keyboard protocol, which the TUI enables where the terminal
supports it (kitty, foot, WezTerm, Ghostty, recent iTerm2, …); on terminals
without it the modifier isn't reported, so Enter just submits. It handles
the usual editing keys — ←/→, **Home/End**, Backspace/Delete, and word ops
(Ctrl+←/→, Ctrl+W) — and ↑/↓ move the cursor between lines. Scroll the transcript
with the **mouse wheel** or **PageUp/PageDown**; it auto-follows the latest output
until you scroll up. To retry an earlier prompt: when the editor is **empty**,
**↑/↓** select an earlier prompt (or **double-click** it) — Enter loads it back
into the editor and rewinds the conversation (transcript and agent history) to
that point, so you can edit and resubmit; Esc cancels the selection. Assistant replies render as
Markdown; on the `openrouter` provider, model reasoning streams into its own
dimmed block before the answer.

**Sessions** are saved per workspace and continue across runs. The conversation
auto-saves after every turn to `~/.margaret/sessions/<workspace-key>/`; use
**`/sessions`** to list this workspace's sessions (newest first), **`/resume <n>`**
to reopen one (repaints the transcript and keeps the model's context), and
**`/new`** to start a fresh session.

Commands: `/theme light|dark` (TUI-local; switches the palette live and saves it
to config), `/plan` and `/build` (toggle the mode, also on Tab), `/new`,
`/sessions`, `/resume <n>`, and the model-side `/tools`,
`/call <name> <json-args>`, `/help`.

## Development workflow

- **Add dependencies with `cargo add`** so we always pull the latest version.
- **`cargo run`** (no `-p`) runs the `margaret-dev` launcher (the workspace's
  `default-members`), which rebuilds the whole workspace and then execs the
  `margaret` TUI — so the runtime-spawned agent/llm/tool binaries are never
  stale. Because `default-members` narrows *build/test* scope to the launcher,
  always pass `--workspace` to build/test/clippy: `cargo build --workspace`,
  `cargo test --workspace`, `cargo clippy --workspace --all-targets`.
- **Keep it formatted and linted:** run `cargo fmt --all` and the `--workspace`
  clippy above before committing; keep clippy clean (no warnings).
- **No `unsafe`.** The workspace forbids it: `[workspace.lints.rust]
  unsafe_code = "forbid"` in the root manifest, with every crate opting in via
  `[lints] workspace = true`. `forbid` is absolute — it can't be overridden by a
  local `#[allow]`. Margaret's safety story is process isolation, not raw
  pointers; if you ever think you need `unsafe`, reach for a safe crate instead.
- **Small crates, one job each.** Prefer adding a new leaf binary/module over
  growing an existing one. Compose; don't centralize.
- **Async only where it earns it.** `tokio` belongs in the agent and llm (real
  concurrency: multiplexing, streaming, cancellation), on a `current_thread`
  runtime. The TUI, tool servers, `config`, and `protocol` are synchronous —
  use `margaret-rpc`'s `frame` helpers, not the async `Peer`. Don't reach for
  `tokio` (or `rt-multi-thread`) without a concrete concurrency need.
- **stdout is sacred** in every child process — JSON-RPC frames only. Logs go to
  `stderr` (via `tracing`). The TUI is the only process that owns the terminal.
- **Test at the boundary:** serde round-trips for protocol types, in-memory
  duplex tests for `margaret-rpc`, direct unit tests for each tool's `call()`.
