//! The **runtime**: the impure shell around the pure core — fully synchronous,
//! no async runtime.
//!
//! It spawns the agent, then runs three blocking reader threads — agent stdout
//! (JSON-RPC frames), agent stderr (logs), and the keyboard — each turning its
//! input into a [`Msg`] on one `std::sync::mpsc` channel. The main thread runs
//! the Elm loop (render → recv → [`update`] → execute commands) and is the sole
//! writer to the agent's stdin. The [`Model`] has a single owner — the loop —
//! so there is no shared mutable state and no locks.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use margaret_protocol::{PROTOCOL_VERSION, PeerInfo, methods, session};
use margaret_rpc::frame;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    DisableMouseCapture, Event, KeyEventKind, KeyboardEnhancementFlags, MouseButton,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::supports_keyboard_enhancement;
use ratatui::layout::Rect;

use crate::message::{Command as Cmd, Msg};
use crate::model::{ApprovalPrompt, Entry, InputPrompt, Model};
use crate::theme::Theme;
use crate::update::update;
use crate::view;

/// Lines moved per mouse-wheel notch.
const WHEEL_STEP: i16 = 3;
/// Two left clicks within this window (same cell) count as a double-click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// Enable mouse **button + SGR** reporting only — `?1000h` (press/release, incl.
/// wheel) and `?1006h` (SGR coordinates). We deliberately omit motion tracking
/// (`?1002h`/`?1003h`, which `EnableMouseCapture` would add) so moving the mouse
/// doesn't spin the input thread. `DisableMouseCapture` turns all of these off.
const ENABLE_MOUSE: &[u8] = b"\x1b[?1000h\x1b[?1006h";

/// JSON-RPC id used for the one-time startup handshake.
const INIT_ID: i64 = 1;

/// Set up everything and run the UI to completion.
pub fn run() -> Result<()> {
    let mut child = Command::new(agent_binary())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning agent binary")?;

    let mut stdin = child.stdin.take().context("agent has no stdin")?;
    let stdout = child.stdout.take().context("agent has no stdout")?;
    let stderr = child.stderr.take().context("agent has no stderr")?;
    let mut reader = BufReader::new(stdout);

    // Handshake before taking over the terminal, so failures print cleanly.
    handshake(&mut stdin, &mut reader).context("session/initialize")?;

    // Start the agent-output readers now; the keyboard reader is started later,
    // *after* the keyboard-enhancement query, so it doesn't eat the reply.
    let (tx, rx) = mpsc::channel::<Msg>();
    spawn_stdout_reader(reader, tx.clone());
    spawn_stderr_reader(stderr, tx.clone());

    // The theme is a TUI concern; read it from the same layered config.
    let theme = Theme::for_kind(margaret_config::load().theme);

    let mut terminal = ratatui::init();
    // Capture the mouse so the wheel scrolls and clicks select. (This takes over
    // the terminal's own selection; that's the trade-off for mouse support.)
    {
        let mut out = std::io::stdout();
        let _ = out.write_all(ENABLE_MOUSE);
        let _ = out.flush();
    }
    // Enable the kitty keyboard protocol so the terminal *disambiguates* keys —
    // without it, Enter and Shift/Alt+Enter send identical bytes and we can't
    // tell them apart. We push unconditionally: terminals that don't support it
    // ignore the escape (the support query is itself flaky and can time out even
    // on capable terminals). All of this happens BEFORE the key-reader thread
    // starts so nothing competes for the terminal's replies. The query result is
    // surfaced as a log line (Ctrl+L) purely as a diagnostic.
    let _ = execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    let supported = supports_keyboard_enhancement().unwrap_or(false);
    let _ = tx.send(Msg::Log(format!(
        "keyboard enhancement (needed for Shift+Enter) supported: {supported}"
    )));
    // Now it's safe to start consuming key events.
    spawn_key_reader(tx);

    let result = event_loop(&mut terminal, &mut stdin, rx, theme);
    let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Perform the `session/initialize` request/response synchronously.
fn handshake(stdin: &mut ChildStdin, reader: &mut impl BufRead) -> Result<()> {
    let workspace = std::env::current_dir()?.to_string_lossy().into_owned();
    let params = serde_json::to_value(session::InitializeParams {
        protocol_version: PROTOCOL_VERSION.to_string(),
        client_info: PeerInfo {
            name: "margaret".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
        workspace,
    })?;
    frame::write_request(stdin, INIT_ID, methods::session::INITIALIZE, params)?;

    loop {
        match frame::read(reader)? {
            Some(frame::Inbound::Response { id, outcome }) if id == INIT_ID => {
                let value = outcome.map_err(|e| anyhow::anyhow!("{e}"))?;
                let result: session::InitializeResult = serde_json::from_value(value)?;
                margaret_protocol::check_protocol_version(&result.protocol_version)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                return Ok(());
            }
            Some(_) => continue, // no other frames are expected pre-init
            None => bail!("agent closed before completing the handshake"),
        }
    }
}

/// The Elm loop: render the model, then fold the next message into it and run
/// whatever commands that produces. Renders on every message (state-driven).
fn event_loop(
    terminal: &mut DefaultTerminal,
    stdin: &mut ChildStdin,
    rx: Receiver<Msg>,
    theme: Theme,
) -> Result<()> {
    let mut model = Model {
        input: crate::update::fresh_input(&theme, ""),
        theme,
        ..Model::default()
    };
    let mut next_id: i64 = INIT_ID + 1;
    let mut last_click: Option<(Instant, u16, u16)> = None;
    loop {
        let area = terminal.draw(|frame| view::view(frame, &model))?.area;
        // Normalise the scroll offset against the just-rendered content so a
        // down-press always responds immediately (no "dead" presses after
        // over-scrolling up). The view clamps display too; this keeps state sane.
        clamp_scroll(&mut model, area);
        if model.should_quit {
            break;
        }
        let Ok(msg) = rx.recv() else {
            break; // all senders dropped
        };
        // A click needs screen geometry (scroll, layout) to resolve, which only
        // the runtime knows — turn a double-click into a semantic SelectEntry,
        // then let `update` handle it like any other message.
        let msg = match msg {
            Msg::Click { column, row } => {
                let now = Instant::now();
                let double = last_click.is_some_and(|(t, c, r)| {
                    now.duration_since(t) < DOUBLE_CLICK && r == row && column.abs_diff(c) <= 1
                });
                if double {
                    last_click = None;
                    match view::entry_at_click(&model, area, row) {
                        Some(idx) => Msg::SelectEntry(idx),
                        None => continue,
                    }
                } else {
                    last_click = Some((now, column, row));
                    continue;
                }
            }
            other => other,
        };
        for command in update(&mut model, msg) {
            execute(command, stdin, &mut next_id);
        }
    }
    Ok(())
}

/// Clamp `model.scroll` to the transcript's content height for `area`, so the
/// offset never exceeds "scrolled to the very top".
fn clamp_scroll(model: &mut Model, area: Rect) {
    let (transcript_area, _, _) = view::layout(area, model.show_logs, view::input_height(model));
    let viewport = view::transcript_viewport(transcript_area);
    let total = view::transcript_lines(model).len() as u16;
    let max = total.saturating_sub(viewport);
    model.scroll = model.scroll.min(max);
}

/// Carry out one command by writing a frame to the agent's stdin.
fn execute(command: Cmd, stdin: &mut ChildStdin, next_id: &mut i64) {
    match command {
        Cmd::SendPrompt(text) => {
            let id = *next_id;
            *next_id += 1;
            let params = serde_json::to_value(session::PromptParams { text }).unwrap_or_default();
            let _ = frame::write_request(stdin, id, methods::session::PROMPT, params);
        }
        Cmd::Cancel => {
            let _ =
                frame::write_notification(stdin, methods::session::CANCEL, serde_json::json!({}));
        }
        Cmd::Respond(request_id, approved) => {
            let value =
                serde_json::to_value(session::ApprovalResponse { approved }).unwrap_or_default();
            let _ = frame::write_response(stdin, request_id, Ok(value));
        }
        Cmd::RespondInput(request_id, answer) => {
            let value = serde_json::to_value(session::InputResponse { answer }).unwrap_or_default();
            let _ = frame::write_response(stdin, request_id, Ok(value));
        }
        Cmd::SetMode(mode) => {
            let params = serde_json::to_value(session::ModeParams { mode }).unwrap_or_default();
            let _ = frame::write_notification(stdin, methods::session::SET_MODE, params);
        }
        Cmd::RespondPlan {
            request_id,
            approved,
            feedback,
        } => {
            let value = serde_json::to_value(session::PlanReviewResponse { approved, feedback })
                .unwrap_or_default();
            let _ = frame::write_response(stdin, request_id, Ok(value));
        }
        Cmd::SaveTheme(kind) => {
            // Best-effort persistence. Errors can't be printed (ratatui owns the
            // terminal); the live theme already changed, so the UI is correct.
            let _ = margaret_config::save_theme(kind);
        }
        Cmd::Rewind(user_message_index) => {
            let params = serde_json::to_value(session::RewindParams { user_message_index })
                .unwrap_or_default();
            let _ = frame::write_notification(stdin, methods::session::REWIND, params);
        }
    }
}

/// Read inbound JSON-RPC frames from the agent and turn them into messages.
fn spawn_stdout_reader(mut reader: BufReader<ChildStdout>, tx: Sender<Msg>) {
    thread::spawn(move || {
        loop {
            match frame::read(&mut reader) {
                Ok(Some(inbound)) => {
                    if let Some(msg) = inbound_to_msg(inbound)
                        && tx.send(msg).is_err()
                    {
                        break;
                    }
                }
                Ok(None) | Err(_) => {
                    let _ = tx.send(Msg::Disconnected);
                    break;
                }
            }
        }
    });
}

/// Map an inbound frame to a [`Msg`], or `None` to ignore it (e.g. responses to
/// our own fire-and-forget requests).
fn inbound_to_msg(inbound: frame::Inbound) -> Option<Msg> {
    match inbound {
        frame::Inbound::Notification { method, params } => match method.as_str() {
            methods::session::MESSAGE_DELTA => {
                serde_json::from_value::<session::MessageDelta>(params)
                    .ok()
                    .map(|delta| Msg::Delta(delta.text))
            }
            methods::session::REASONING_DELTA => {
                serde_json::from_value::<session::ReasoningDelta>(params)
                    .ok()
                    .map(|delta| Msg::Reasoning(delta.text))
            }
            methods::session::TOOL_CALL => serde_json::from_value::<session::ToolCall>(params)
                .ok()
                .map(|call| Msg::ToolCall {
                    tool: call.tool,
                    arguments: call.arguments,
                }),
            methods::session::TOOL_RESULT => serde_json::from_value::<session::ToolResult>(params)
                .ok()
                .map(|res| Msg::ToolResult {
                    content: res.content,
                    is_error: res.is_error,
                }),
            methods::session::TURN_COMPLETE => Some(Msg::TurnComplete),
            methods::session::MODE_CHANGED => serde_json::from_value::<session::ModeParams>(params)
                .ok()
                .map(|p| Msg::ModeChanged(p.mode)),
            methods::session::RESTORE => serde_json::from_value::<session::RestoreParams>(params)
                .ok()
                .map(|p| Msg::Restore(p.entries.into_iter().map(restore_entry).collect())),
            _ => None,
        },
        frame::Inbound::Request { id, method, params }
            if method == methods::session::REQUEST_PLAN_REVIEW =>
        {
            serde_json::from_value::<session::PlanReviewRequest>(params)
                .ok()
                .map(|request| Msg::PlanReviewRequested {
                    plan: request.plan,
                    request_id: id,
                })
        }
        frame::Inbound::Request { id, method, params }
            if method == methods::session::REQUEST_APPROVAL =>
        {
            serde_json::from_value::<session::ApprovalRequest>(params)
                .ok()
                .map(|request| {
                    Msg::ApprovalRequested(ApprovalPrompt {
                        tool: request.tool,
                        arguments: request.arguments,
                        risk: format!("{:?}", request.risk),
                        request_id: id,
                    })
                })
        }
        frame::Inbound::Request { id, method, params }
            if method == methods::session::REQUEST_INPUT =>
        {
            serde_json::from_value::<session::InputRequest>(params)
                .ok()
                .map(|request| {
                    let chosen = vec![false; request.options.len()];
                    Msg::InputRequested(InputPrompt {
                        question: request.question,
                        format: request.format,
                        options: request.options,
                        request_id: id,
                        cursor: 0,
                        chosen,
                    })
                })
        }
        // Unknown requests and responses to our prompts are ignored.
        frame::Inbound::Request { .. } | frame::Inbound::Response { .. } => None,
    }
}

/// Map a protocol transcript entry (from `session/restore`) to a model entry.
fn restore_entry(entry: session::TranscriptEntry) -> Entry {
    match entry {
        session::TranscriptEntry::User(text) => Entry::User(text),
        session::TranscriptEntry::Assistant(text) => Entry::Assistant(text),
        session::TranscriptEntry::Plan(text) => Entry::Plan(text),
        session::TranscriptEntry::Tool {
            tool,
            arguments,
            result,
            is_error,
        } => Entry::Tool {
            tool,
            arguments,
            result: Some(result),
            is_error,
        },
    }
}

/// Read the agent's stderr line-by-line: tee each line to `margaret-agent.log`
/// and forward it as a [`Msg::Log`].
fn spawn_stderr_reader(stderr: ChildStderr, tx: Sender<Msg>) {
    thread::spawn(move || {
        let mut file = std::fs::File::create("margaret-agent.log").ok();
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            if let Some(file) = file.as_mut() {
                let _ = writeln!(file, "{line}");
            }
            if tx.send(Msg::Log(line)).is_err() {
                break;
            }
        }
    });
}

/// crossterm's `read` is blocking, so run it on a dedicated thread and funnel
/// key presses and mouse-wheel scrolls into the channel.
fn spawn_key_reader(tx: Sender<Msg>) {
    thread::spawn(move || {
        loop {
            let msg = match ratatui::crossterm::event::read() {
                // Press and Repeat (the kitty protocol emits Repeat for held keys;
                // without it we'd lose auto-repeat once enhancement is on).
                Ok(Event::Key(key))
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    Some(Msg::Key(key))
                }
                Ok(Event::Mouse(m)) => match m.kind {
                    MouseEventKind::ScrollUp => Some(Msg::Scroll(WHEEL_STEP)),
                    MouseEventKind::ScrollDown => Some(Msg::Scroll(-WHEEL_STEP)),
                    MouseEventKind::Down(MouseButton::Left) => Some(Msg::Click {
                        column: m.column,
                        row: m.row,
                    }),
                    _ => None,
                },
                Ok(_) => None,
                Err(_) => break,
            };
            if let Some(msg) = msg
                && tx.send(msg).is_err()
            {
                break;
            }
        }
    });
}

/// Resolve the agent binary: a sibling of this executable (the usual dev case),
/// falling back to a bare name found on `PATH`.
fn agent_binary() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("margaret-agent")))
        .filter(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("margaret-agent"))
}
