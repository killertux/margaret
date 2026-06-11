//! The **update** function: `(Model, Msg) -> Vec<Command>`.
//!
//! The one place the model changes. It is pure — it mutates the model and
//! returns commands describing effects, but performs no IO itself — which makes
//! it directly unit-testable (see the tests below).

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui_textarea::{CursorMove, TextArea};

use margaret_config::ThemeKind;
use margaret_protocol::session::{AskFormat, Mode};

use crate::message::{Command, Msg};
use crate::model::{Entry, Model};
use crate::theme::Theme;

/// Lines moved per PageUp/PageDown.
const PAGE_STEP: i32 = 10;

/// Build a fresh prompt [`TextArea`] styled for `theme`, holding `text` with the
/// cursor at the end. Used to initialise, clear, and load-for-retry the input.
pub fn fresh_input(theme: &Theme, text: &str) -> TextArea<'static> {
    let mut input = if text.is_empty() {
        TextArea::default()
    } else {
        TextArea::new(text.split('\n').map(str::to_string).collect())
    };
    style_input(&mut input, theme);
    input.move_cursor(CursorMove::Bottom);
    input.move_cursor(CursorMove::End);
    input
}

/// Apply the theme's colours to the prompt editor (text + block cursor).
fn style_input(input: &mut TextArea<'static>, theme: &Theme) {
    let base = Style::new().bg(theme.bg).fg(theme.fg);
    input.set_style(base);
    input.set_cursor_line_style(base); // no special underline on the cursor's line
    input.set_cursor_style(Style::new().bg(theme.fg).fg(theme.bg)); // block cursor
}

/// The current prompt text (lines joined with `\n`).
fn input_text(model: &Model) -> String {
    model.input.lines().join("\n")
}

/// Replace the prompt editor with an empty, themed one.
fn clear_input(model: &mut Model) {
    model.input = fresh_input(&model.theme, "");
}

/// True for the "insert a newline" chord — **Shift+Enter** (or Alt+Enter); plain
/// Enter submits. The modifier is only reported when the terminal disambiguates
/// keys via the kitty keyboard protocol, which the runtime enables where
/// supported (see `runtime::run`); otherwise Enter always submits.
fn is_newline_chord(key: &KeyEvent) -> bool {
    key.code == KeyCode::Enter
        && key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
}

/// Apply a message to the model, returning any side effects to perform.
pub fn update(model: &mut Model, msg: Msg) -> Vec<Command> {
    match msg {
        Msg::Delta(text) => {
            append_delta(model, &text);
            vec![]
        }
        Msg::Reasoning(text) => {
            append_reasoning(model, &text);
            vec![]
        }
        Msg::ToolCall { tool, arguments } => {
            model.transcript.push(Entry::Tool {
                tool,
                arguments,
                result: None,
                is_error: false,
            });
            vec![]
        }
        Msg::ToolResult { content, is_error } => {
            attach_tool_result(model, content, is_error);
            vec![]
        }
        Msg::TurnComplete => {
            model.working = false;
            vec![]
        }
        Msg::Log(line) => {
            push_log(model, line);
            vec![]
        }
        Msg::ApprovalRequested(prompt) => {
            model.approval = Some(prompt);
            vec![]
        }
        Msg::InputRequested(prompt) => {
            clear_input(model); // a fresh buffer for a `text` answer
            model.question = Some(prompt);
            vec![]
        }
        Msg::ModeChanged(mode) => {
            model.mode = mode;
            vec![]
        }
        Msg::PlanReviewRequested { plan, request_id } => {
            model.transcript.push(Entry::Plan(plan));
            model.plan_review = Some(crate::model::PlanPrompt { request_id });
            model.plan_feedback = false;
            clear_input(model);
            model.scroll = 0;
            vec![]
        }
        Msg::Restore(entries) => {
            // A new/resumed session replaces the whole transcript and any
            // transient UI state.
            model.transcript = entries;
            model.selected = None;
            model.approval = None;
            model.question = None;
            model.plan_review = None;
            model.plan_feedback = false;
            clear_input(model);
            model.scroll = 0;
            vec![]
        }
        Msg::Scroll(delta) => {
            scroll(model, i32::from(delta));
            vec![]
        }
        Msg::SelectEntry(idx) => {
            select_entry(model, idx);
            vec![]
        }
        // The runtime resolves clicks into `SelectEntry`; never reaches here.
        Msg::Click { .. } => vec![],
        Msg::Disconnected => {
            model.should_quit = true;
            vec![]
        }
        Msg::Key(key) => on_key(model, key),
    }
}

/// Append streamed text to the current assistant block, starting a fresh one if
/// the last entry isn't assistant text (e.g. right after a tool block). This is
/// what keeps pre-tool and post-tool prose in separate blocks.
fn append_delta(model: &mut Model, text: &str) {
    match model.transcript.last_mut() {
        Some(Entry::Assistant(existing)) => existing.push_str(text),
        _ => model.transcript.push(Entry::Assistant(text.to_string())),
    }
}

/// Append streamed reasoning to the current reasoning block, starting a fresh
/// one if the last entry isn't reasoning (so it sits in its own block, ahead of
/// the answer the model streams afterward).
fn append_reasoning(model: &mut Model, text: &str) {
    match model.transcript.last_mut() {
        Some(Entry::Reasoning(existing)) => existing.push_str(text),
        _ => model.transcript.push(Entry::Reasoning(text.to_string())),
    }
}

/// Attach a tool's result to the most recent open tool block.
fn attach_tool_result(model: &mut Model, content: String, is_error: bool) {
    if let Some(Entry::Tool {
        result,
        is_error: e,
        ..
    }) = model.transcript.last_mut()
    {
        *result = Some(content);
        *e = is_error;
    }
}

/// Adjust the scroll-back offset. Positive scrolls toward older content (up),
/// negative toward the latest (down). Saturates at `[0, u16::MAX]`; the runtime
/// clamps it to the actual content height each frame.
fn scroll(model: &mut Model, delta: i32) {
    let next = i32::from(model.scroll) + delta;
    model.scroll = next.clamp(0, i32::from(u16::MAX)) as u16;
}

/// A transcript entry the user can select to retry: a `User` message that is a
/// real prompt (not a `/command`, which never reached the agent's history).
fn is_prompt(entry: &Entry) -> bool {
    matches!(entry, Entry::User(text) if !text.starts_with('/'))
}

/// Move the retry selection to the previous (older) prompt. With nothing
/// selected, this enters selection at the most recent prompt.
fn select_prev_prompt(model: &mut Model) {
    let before = model.selected.unwrap_or(model.transcript.len());
    if let Some(idx) = model
        .transcript
        .iter()
        .enumerate()
        .rfind(|(i, e)| *i < before && is_prompt(e))
        .map(|(i, _)| i)
    {
        model.selected = Some(idx);
    }
}

/// Move the retry selection to the next (newer) prompt; past the newest, leave
/// selection mode. Does nothing when not already selecting.
fn select_next_prompt(model: &mut Model) {
    let Some(current) = model.selected else {
        return;
    };
    model.selected = model
        .transcript
        .iter()
        .enumerate()
        .find(|(i, e)| *i > current && is_prompt(e))
        .map(|(i, _)| i);
}

/// Select the entry at `idx` for retry, if it is a real prompt. Used by the
/// double-click path (the runtime resolves the click to an index first).
fn select_entry(model: &mut Model, idx: usize) {
    if model.transcript.get(idx).is_some_and(is_prompt) {
        model.selected = Some(idx);
    }
}

/// Load the selected prompt back into the input and rewind to it: truncate the
/// transcript at `idx` and tell the agent to drop history from that turn on, so
/// the user can edit and resubmit. Returns the rewind command (indexed by the
/// number of real prompts before `idx`, matching the agent's history count).
fn retry_from(model: &mut Model, idx: usize) -> Vec<Command> {
    let Some(Entry::User(text)) = model.transcript.get(idx) else {
        return vec![];
    };
    let text = text.clone();
    let user_index = model.transcript[..idx]
        .iter()
        .filter(|e| is_prompt(e))
        .count() as u32;

    model.transcript.truncate(idx);
    model.input = fresh_input(&model.theme, &text);
    model.scroll = 0;
    vec![Command::Rewind(user_index)]
}

/// Handle the TUI-local `/theme [light|dark]` command: echo it, switch the live
/// palette, and (on a real change) ask the runtime to persist the choice.
fn set_theme(model: &mut Model, arg: &str, full: &str) -> Vec<Command> {
    model.transcript.push(Entry::User(full.to_string()));

    if arg.is_empty() {
        model.transcript.push(Entry::Assistant(format!(
            "current theme: **{}** — usage: `/theme light` or `/theme dark`",
            model.theme.kind.as_str()
        )));
        return vec![];
    }

    match ThemeKind::parse(arg) {
        Some(kind) => {
            model.theme = Theme::for_kind(kind);
            style_input(&mut model.input, &model.theme); // re-skin the prompt editor
            model.transcript.push(Entry::Assistant(format!(
                "theme set to **{}**",
                kind.as_str()
            )));
            vec![Command::SaveTheme(kind)]
        }
        None => {
            model.transcript.push(Entry::Assistant(format!(
                "unknown theme `{arg}` — try `light` or `dark`"
            )));
            vec![]
        }
    }
}

/// Push a log line, trimming the ring buffer to its cap.
fn push_log(model: &mut Model, line: String) {
    model.logs.push(line);
    let overflow = model.logs.len().saturating_sub(crate::model::MAX_LOG_LINES);
    if overflow > 0 {
        model.logs.drain(0..overflow);
    }
}

/// Interpret a key press.
fn on_key(model: &mut Model, key: KeyEvent) -> Vec<Command> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    // Ctrl+C always quits; Ctrl+L toggles the log pane — both anytime.
    if ctrl {
        match key.code {
            KeyCode::Char('c') => model.should_quit = true,
            KeyCode::Char('l') => model.show_logs = !model.show_logs,
            _ => {}
        }
        return vec![];
    }

    // Tab toggles plan/build mode (only when idle and no modal is up). The agent
    // is authoritative and echoes `modeChanged`; we flip optimistically so the
    // banner responds instantly.
    if key.code == KeyCode::Tab
        && !model.working
        && model.approval.is_none()
        && model.question.is_none()
        && model.plan_review.is_none()
    {
        let next = match model.mode {
            Mode::Build => Mode::Plan,
            Mode::Plan => Mode::Build,
        };
        model.mode = next;
        return vec![Command::SetMode(next)];
    }

    // ↑/↓ selects an earlier prompt to retry (shell-history style) — but only
    // when there's no modal, nothing is in flight, and the editor is empty (or
    // already selecting). With text in the box, ↑/↓ move the cursor instead, so
    // multiline editing works; history never races an in-flight turn.
    if !model.working
        && model.approval.is_none()
        && model.question.is_none()
        && model.plan_review.is_none()
        && (model.selected.is_some() || model.input.is_empty())
    {
        match key.code {
            KeyCode::Up => {
                select_prev_prompt(model);
                return vec![];
            }
            KeyCode::Down => {
                select_next_prompt(model);
                return vec![];
            }
            _ => {}
        }
    }

    // Transcript scrolling works anytime. (Home/End are left to the editor for
    // line navigation; PageUp/PageDown + the mouse wheel scroll the transcript.)
    match key.code {
        KeyCode::PageUp => {
            scroll(model, PAGE_STEP);
            return vec![];
        }
        KeyCode::PageDown => {
            scroll(model, -PAGE_STEP);
            return vec![];
        }
        _ => {}
    }

    // A pending approval captures keys: y/Enter approves, n/Esc denies.
    if model.approval.is_some() {
        let decision = match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Some(true),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(false),
            _ => None,
        };
        return match decision {
            Some(approved) => match model.approval.take() {
                Some(prompt) => vec![Command::Respond(prompt.request_id, approved)],
                None => vec![],
            },
            None => vec![],
        };
    }

    // A pending plan review captures keys.
    if model.plan_review.is_some() {
        return on_plan_review_key(model, key);
    }

    // A pending question captures keys; how depends on its format.
    if model.question.is_some() {
        return on_question_key(model, key);
    }

    // Alt/Shift+Enter inserts a newline; plain Enter (below) submits.
    if is_newline_chord(&key) {
        model.input.insert_newline();
        return vec![];
    }

    match key.code {
        // Esc clears a retry selection, else cancels an in-flight turn, else quits.
        KeyCode::Esc => {
            if model.selected.take().is_some() {
                return vec![];
            }
            if model.working {
                return vec![Command::Cancel];
            }
            model.should_quit = true;
            vec![]
        }
        // Enter on a selection loads that prompt for retry; otherwise it submits.
        KeyCode::Enter if model.selected.is_some() => {
            let idx = model.selected.take().expect("selected is some");
            retry_from(model, idx)
        }
        KeyCode::Enter => {
            let text = input_text(model).trim().to_string();
            if text.is_empty() || model.working {
                return vec![];
            }
            clear_input(model);
            model.scroll = 0; // follow the latest after sending
            // `/theme` is handled in the TUI (it re-skins the UI and persists the
            // choice); everything else is a turn for the agent.
            if let Some(rest) = text.strip_prefix("/theme") {
                return set_theme(model, rest.trim(), &text);
            }
            model.transcript.push(Entry::User(text.clone()));
            model.working = true;
            vec![Command::SendPrompt(text)]
        }
        // Everything else (chars, Backspace/Delete, ←/→, Home/End, word ops, and
        // ↑/↓ when not navigating history) is handled by the editor widget.
        _ => {
            model.input.input(key);
            vec![]
        }
    }
}

/// Drive a pending question by format. Returns a `RespondInput` command once the
/// user answers (or dismisses with Esc → empty answer); otherwise `vec![]` while
/// still collecting input.
fn on_question_key(model: &mut Model, key: KeyEvent) -> Vec<Command> {
    let format = match &model.question {
        Some(p) => p.format,
        None => return vec![],
    };

    // Esc always dismisses with an empty answer, whatever the format.
    if key.code == KeyCode::Esc {
        return finish_question(model, String::new());
    }

    match format {
        AskFormat::Text if is_newline_chord(&key) => {
            model.input.insert_newline();
            vec![]
        }
        AskFormat::Text => match key.code {
            KeyCode::Enter => {
                let answer = input_text(model).trim().to_string();
                finish_question(model, answer)
            }
            // All editing keys go to the prompt editor.
            _ => {
                model.input.input(key);
                vec![]
            }
        },
        AskFormat::Confirm => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => finish_question(model, "yes".to_string()),
            KeyCode::Char('n') | KeyCode::Char('N') => finish_question(model, "no".to_string()),
            _ => vec![],
        },
        AskFormat::Select => {
            let p = model.question.as_mut().expect("question is some");
            match key.code {
                KeyCode::Up => {
                    p.cursor = p.cursor.saturating_sub(1);
                    vec![]
                }
                KeyCode::Down => {
                    if p.cursor + 1 < p.options.len() {
                        p.cursor += 1;
                    }
                    vec![]
                }
                KeyCode::Enter => {
                    let answer = p.options.get(p.cursor).cloned().unwrap_or_default();
                    finish_question(model, answer)
                }
                _ => vec![],
            }
        }
        AskFormat::Multiselect => {
            let p = model.question.as_mut().expect("question is some");
            match key.code {
                KeyCode::Up => {
                    p.cursor = p.cursor.saturating_sub(1);
                    vec![]
                }
                KeyCode::Down => {
                    if p.cursor + 1 < p.options.len() {
                        p.cursor += 1;
                    }
                    vec![]
                }
                KeyCode::Char(' ') => {
                    if let Some(slot) = p.chosen.get_mut(p.cursor) {
                        *slot = !*slot;
                    }
                    vec![]
                }
                KeyCode::Enter => {
                    let answer = p
                        .options
                        .iter()
                        .zip(&p.chosen)
                        .filter(|(_, chosen)| **chosen)
                        .map(|(option, _)| option.clone())
                        .collect::<Vec<_>>()
                        .join(", ");
                    finish_question(model, answer)
                }
                _ => vec![],
            }
        }
    }
}

/// Take the pending question, clear the text buffer, and answer it by id.
fn finish_question(model: &mut Model, answer: String) -> Vec<Command> {
    clear_input(model);
    match model.question.take() {
        Some(prompt) => vec![Command::RespondInput(prompt.request_id, answer)],
        None => vec![],
    }
}

/// Drive a pending plan review: `a`/Enter approves; `r` starts typing a change
/// request (`input` becomes the feedback buffer, Enter submits it); Esc keeps
/// planning (revise with no feedback). Approving/keeping-planning resolves the
/// request; requesting changes also resolves it (the model revises and
/// re-presents).
fn on_plan_review_key(model: &mut Model, key: KeyEvent) -> Vec<Command> {
    if model.plan_feedback {
        if is_newline_chord(&key) {
            model.input.insert_newline();
            return vec![];
        }
        return match key.code {
            KeyCode::Enter => {
                let feedback = input_text(model).trim().to_string();
                finish_plan(model, false, feedback)
            }
            KeyCode::Esc => {
                // Back out of typing; keep the approve / request-changes prompt.
                model.plan_feedback = false;
                clear_input(model);
                vec![]
            }
            // All editing keys go to the prompt editor.
            _ => {
                model.input.input(key);
                vec![]
            }
        };
    }

    match key.code {
        KeyCode::Char('a') | KeyCode::Char('A') | KeyCode::Enter => {
            finish_plan(model, true, String::new())
        }
        KeyCode::Char('r') | KeyCode::Char('R') => {
            model.plan_feedback = true;
            clear_input(model);
            vec![]
        }
        KeyCode::Esc => finish_plan(model, false, String::new()),
        _ => vec![],
    }
}

/// Resolve the pending plan review, clearing the modal and feedback buffer.
fn finish_plan(model: &mut Model, approved: bool, feedback: String) -> Vec<Command> {
    model.plan_feedback = false;
    clear_input(model);
    match model.plan_review.take() {
        Some(prompt) => vec![Command::RespondPlan {
            request_id: prompt.request_id,
            approved,
            feedback,
        }],
        None => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ApprovalPrompt, InputPrompt};

    fn key(code: KeyCode) -> Msg {
        Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(c: char) -> Msg {
        Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    /// A model whose prompt editor already holds `text`.
    fn with_input(text: &str) -> Model {
        Model {
            input: fresh_input(&Theme::default(), text),
            ..Model::default()
        }
    }

    #[test]
    fn typing_appends_to_input() {
        let mut m = Model::default();
        update(&mut m, key(KeyCode::Char('h')));
        update(&mut m, key(KeyCode::Char('i')));
        assert_eq!(input_text(&m), "hi");
        update(&mut m, key(KeyCode::Backspace));
        assert_eq!(input_text(&m), "h");
    }

    #[test]
    fn enter_submits_a_prompt_and_marks_working() {
        let mut m = with_input("do it");
        let cmds = update(&mut m, key(KeyCode::Enter));
        assert!(matches!(cmds.as_slice(), [Command::SendPrompt(t)] if t == "do it"));
        assert!(m.working);
        assert!(m.input.is_empty());
        // Just the user block; the assistant block is created on the first delta.
        assert_eq!(m.transcript.len(), 1);
        assert!(matches!(&m.transcript[0], Entry::User(t) if t == "do it"));
    }

    #[test]
    fn shift_enter_inserts_newline_and_does_not_submit() {
        let mut m = with_input("line one");
        let cmds = update(&mut m, shift(KeyCode::Enter)); // Shift+Enter
        assert!(cmds.is_empty(), "newline chord must not submit");
        update(&mut m, key(KeyCode::Char('x')));
        assert_eq!(input_text(&m), "line one\nx", "a newline was inserted");
        // Plain Enter then submits the whole multiline buffer.
        let cmds = update(&mut m, key(KeyCode::Enter));
        assert!(matches!(cmds.as_slice(), [Command::SendPrompt(t)] if t == "line one\nx"));
    }

    #[test]
    fn theme_command_switches_palette_and_persists_without_a_turn() {
        let mut m = with_input("/theme dark");
        assert_eq!(m.theme.kind, ThemeKind::Light); // default
        let cmds = update(&mut m, key(KeyCode::Enter));
        assert_eq!(m.theme.kind, ThemeKind::Dark);
        assert!(!m.working, "a theme change is not an agent turn");
        assert!(matches!(
            cmds.as_slice(),
            [Command::SaveTheme(ThemeKind::Dark)]
        ));
        // Echoed command + a confirmation, no prompt sent.
        assert!(matches!(&m.transcript[0], Entry::User(t) if t == "/theme dark"));
    }

    #[test]
    fn unknown_theme_is_reported_and_does_not_persist() {
        let mut m = with_input("/theme neon");
        let cmds = update(&mut m, key(KeyCode::Enter));
        assert!(cmds.is_empty());
        assert_eq!(m.theme.kind, ThemeKind::Light); // unchanged
    }

    #[test]
    fn scrolling_moves_offset_and_clamps_at_bottom() {
        let mut m = Model::default();
        update(&mut m, Msg::Scroll(3)); // wheel up
        assert_eq!(m.scroll, 3);
        update(&mut m, key(KeyCode::PageUp));
        assert_eq!(m.scroll, 3 + PAGE_STEP as u16);
        update(&mut m, key(KeyCode::PageDown));
        assert_eq!(m.scroll, 3);
        update(&mut m, Msg::Scroll(-10)); // down past bottom saturates at 0
        assert_eq!(m.scroll, 0);
    }

    #[test]
    fn submitting_a_prompt_returns_to_the_bottom() {
        let mut m = with_input("hi");
        m.scroll = 25;
        update(&mut m, key(KeyCode::Enter));
        assert_eq!(m.scroll, 0, "sending a turn re-follows the latest");
    }

    #[test]
    fn scrolling_works_during_an_approval() {
        let mut m = Model {
            approval: Some(approval(1)),
            ..Model::default()
        };
        update(&mut m, key(KeyCode::PageUp));
        assert_eq!(m.scroll, PAGE_STEP as u16);
        assert!(
            m.approval.is_some(),
            "scrolling does not dismiss the prompt"
        );
    }

    fn shift(code: KeyCode) -> Msg {
        Msg::Key(KeyEvent::new(code, KeyModifiers::SHIFT))
    }

    /// Transcript with two real prompts (p0, p1) and a `/tools` command between.
    fn convo() -> Model {
        Model {
            transcript: vec![
                Entry::User("p0".into()),
                Entry::Assistant("a0".into()),
                Entry::User("/tools".into()),
                Entry::Assistant("tools…".into()),
                Entry::User("p1".into()),
                Entry::Assistant("a1".into()),
            ],
            ..Model::default()
        }
    }

    #[test]
    fn shift_up_selects_prompts_newest_first_and_skips_commands() {
        let mut m = convo();
        update(&mut m, shift(KeyCode::Up));
        assert_eq!(m.selected, Some(4), "newest prompt first");
        update(&mut m, shift(KeyCode::Up));
        assert_eq!(m.selected, Some(0), "skips the /tools command at idx 2");
        update(&mut m, shift(KeyCode::Up));
        assert_eq!(m.selected, Some(0), "stays at the oldest");
    }

    #[test]
    fn shift_down_walks_newer_then_exits_selection() {
        let mut m = convo();
        m.selected = Some(0);
        update(&mut m, shift(KeyCode::Down));
        assert_eq!(m.selected, Some(4));
        update(&mut m, shift(KeyCode::Down));
        assert_eq!(m.selected, None, "past the newest leaves selection mode");
    }

    #[test]
    fn enter_on_selection_loads_prompt_truncates_and_rewinds() {
        let mut m = convo();
        m.selected = Some(4); // p1
        let cmds = update(&mut m, key(KeyCode::Enter));
        assert_eq!(
            input_text(&m),
            "p1",
            "selected prompt is loaded for editing"
        );
        assert_eq!(m.transcript.len(), 4, "everything from p1 on is removed");
        assert_eq!(m.selected, None);
        assert!(!m.working, "loading a retry does not submit");
        // One real prompt (p0) precedes p1 → rewind to user index 1.
        assert!(matches!(cmds.as_slice(), [Command::Rewind(1)]));
    }

    #[test]
    fn esc_clears_selection_before_quitting() {
        let mut m = convo();
        m.selected = Some(4);
        assert!(update(&mut m, key(KeyCode::Esc)).is_empty());
        assert_eq!(m.selected, None);
        assert!(!m.should_quit, "first Esc only clears the selection");
    }

    #[test]
    fn plain_arrows_select_without_shift() {
        let mut m = convo();
        update(&mut m, key(KeyCode::Up)); // no Shift modifier
        assert_eq!(m.selected, Some(4));
    }

    #[test]
    fn select_entry_targets_prompts_only() {
        let mut m = convo();
        update(&mut m, Msg::SelectEntry(4)); // p1 (a prompt)
        assert_eq!(m.selected, Some(4));
        update(&mut m, Msg::SelectEntry(2)); // the /tools command — not selectable
        assert_eq!(m.selected, Some(4), "non-prompt clicks are ignored");
        update(&mut m, Msg::SelectEntry(1)); // an assistant block
        assert_eq!(m.selected, Some(4), "assistant blocks are not selectable");
        update(&mut m, Msg::SelectEntry(99)); // out of range
        assert_eq!(m.selected, Some(4));
    }

    #[test]
    fn enter_is_ignored_while_working_or_empty() {
        let mut m = Model::default();
        assert!(update(&mut m, key(KeyCode::Enter)).is_empty()); // empty input
        m.input = fresh_input(&m.theme, "x");
        m.working = true;
        assert!(update(&mut m, key(KeyCode::Enter)).is_empty()); // busy
    }

    #[test]
    fn deltas_open_and_extend_one_assistant_block() {
        let mut m = Model::default();
        update(&mut m, Msg::Delta("hel".into()));
        update(&mut m, Msg::Delta("lo".into()));
        assert_eq!(m.transcript.len(), 1);
        assert!(matches!(&m.transcript[0], Entry::Assistant(t) if t == "hello"));
    }

    #[test]
    fn reasoning_forms_its_own_block_before_the_answer() {
        let mut m = Model::default();
        update(&mut m, Msg::Reasoning("think".into()));
        update(&mut m, Msg::Reasoning("ing".into()));
        update(&mut m, Msg::Delta("answer".into()));
        assert_eq!(m.transcript.len(), 2);
        assert!(matches!(&m.transcript[0], Entry::Reasoning(t) if t == "thinking"));
        assert!(matches!(&m.transcript[1], Entry::Assistant(t) if t == "answer"));
    }

    #[test]
    fn tool_activity_is_its_own_block_and_splits_assistant_prose() {
        let mut m = Model::default();
        update(&mut m, Msg::Delta("before".into()));
        update(
            &mut m,
            Msg::ToolCall {
                tool: "read_file".into(),
                arguments: "{}".into(),
            },
        );
        update(
            &mut m,
            Msg::ToolResult {
                content: "ok".into(),
                is_error: false,
            },
        );
        update(&mut m, Msg::Delta("after".into()));

        // Three distinct blocks: assistant / tool / assistant — not one mush.
        assert_eq!(m.transcript.len(), 3);
        assert!(matches!(&m.transcript[0], Entry::Assistant(t) if t == "before"));
        assert!(matches!(
            &m.transcript[1],
            Entry::Tool { tool, result: Some(r), is_error: false, .. }
                if tool == "read_file" && r == "ok"
        ));
        assert!(matches!(&m.transcript[2], Entry::Assistant(t) if t == "after"));
    }

    #[test]
    fn turn_complete_clears_working() {
        let mut m = Model {
            working: true,
            ..Model::default()
        };
        update(&mut m, Msg::TurnComplete);
        assert!(!m.working);
    }

    #[test]
    fn ctrl_l_toggles_logs_and_ctrl_c_quits() {
        let mut m = Model::default();
        update(&mut m, ctrl('l'));
        assert!(m.show_logs);
        update(&mut m, ctrl('l'));
        assert!(!m.show_logs);
        update(&mut m, ctrl('c'));
        assert!(m.should_quit);
    }

    #[test]
    fn esc_cancels_when_working_else_quits() {
        let mut working = Model {
            working: true,
            ..Model::default()
        };
        assert!(matches!(
            update(&mut working, key(KeyCode::Esc)).as_slice(),
            [Command::Cancel]
        ));
        assert!(!working.should_quit);

        let mut idle = Model::default();
        assert!(update(&mut idle, key(KeyCode::Esc)).is_empty());
        assert!(idle.should_quit);
    }

    fn approval(request_id: i64) -> ApprovalPrompt {
        ApprovalPrompt {
            tool: "write_file".into(),
            arguments: "{}".into(),
            risk: "Mutating".into(),
            request_id,
        }
    }

    #[test]
    fn approval_decision_responds_and_clears_prompt() {
        let mut m = Model {
            approval: Some(approval(7)),
            ..Model::default()
        };

        let cmds = update(&mut m, key(KeyCode::Char('y')));
        assert!(m.approval.is_none(), "prompt should be cleared");
        assert!(matches!(cmds.as_slice(), [Command::Respond(7, true)]));
    }

    #[test]
    fn keys_are_ignored_during_approval_except_decision() {
        let mut m = Model {
            approval: Some(approval(1)),
            ..Model::default()
        };
        // A plain char does not type into the input nor answer the prompt.
        assert!(update(&mut m, key(KeyCode::Char('x'))).is_empty());
        assert!(m.input.is_empty());
        assert!(m.approval.is_some());
    }

    fn question(format: AskFormat, options: &[&str]) -> InputPrompt {
        InputPrompt {
            question: "?".into(),
            format,
            options: options.iter().map(|s| s.to_string()).collect(),
            request_id: 9,
            cursor: 0,
            chosen: vec![false; options.len()],
        }
    }

    fn with_question(q: InputPrompt) -> Model {
        Model {
            question: Some(q),
            ..Model::default()
        }
    }

    #[test]
    fn text_question_types_then_answers_on_enter() {
        let mut m = with_question(question(AskFormat::Text, &[]));
        update(&mut m, key(KeyCode::Char('h')));
        update(&mut m, key(KeyCode::Char('i')));
        let cmds = update(&mut m, key(KeyCode::Enter));
        assert!(matches!(cmds.as_slice(), [Command::RespondInput(9, a)] if a == "hi"));
        assert!(m.question.is_none(), "the question is cleared");
        assert!(m.input.is_empty(), "the buffer is cleared after answering");
    }

    #[test]
    fn confirm_question_answers_yes_or_no() {
        let mut m = with_question(question(AskFormat::Confirm, &[]));
        let cmds = update(&mut m, key(KeyCode::Char('y')));
        assert!(matches!(cmds.as_slice(), [Command::RespondInput(9, a)] if a == "yes"));

        let mut m = with_question(question(AskFormat::Confirm, &[]));
        let cmds = update(&mut m, key(KeyCode::Char('n')));
        assert!(matches!(cmds.as_slice(), [Command::RespondInput(9, a)] if a == "no"));
    }

    #[test]
    fn select_question_moves_cursor_and_answers_choice() {
        let mut m = with_question(question(AskFormat::Select, &["a", "b", "c"]));
        update(&mut m, key(KeyCode::Down));
        update(&mut m, key(KeyCode::Down));
        update(&mut m, key(KeyCode::Up)); // back to index 1
        let cmds = update(&mut m, key(KeyCode::Enter));
        assert!(matches!(cmds.as_slice(), [Command::RespondInput(9, a)] if a == "b"));
    }

    #[test]
    fn multiselect_toggles_and_joins_chosen() {
        let mut m = with_question(question(AskFormat::Multiselect, &["a", "b", "c"]));
        update(&mut m, key(KeyCode::Char(' '))); // toggle a
        update(&mut m, key(KeyCode::Down));
        update(&mut m, key(KeyCode::Down));
        update(&mut m, key(KeyCode::Char(' '))); // toggle c
        let cmds = update(&mut m, key(KeyCode::Enter));
        assert!(matches!(cmds.as_slice(), [Command::RespondInput(9, a)] if a == "a, c"));
    }

    #[test]
    fn esc_dismisses_a_question_with_an_empty_answer() {
        let mut m = with_question(question(AskFormat::Select, &["a", "b"]));
        let cmds = update(&mut m, key(KeyCode::Esc));
        assert!(matches!(cmds.as_slice(), [Command::RespondInput(9, a)] if a.is_empty()));
        assert!(m.question.is_none());
    }

    #[test]
    fn tab_toggles_mode_and_emits_setmode() {
        let mut m = Model::default();
        assert_eq!(m.mode, Mode::Build); // default
        let cmds = update(&mut m, key(KeyCode::Tab));
        assert_eq!(m.mode, Mode::Plan);
        assert!(matches!(cmds.as_slice(), [Command::SetMode(Mode::Plan)]));
        let cmds = update(&mut m, key(KeyCode::Tab));
        assert_eq!(m.mode, Mode::Build);
        assert!(matches!(cmds.as_slice(), [Command::SetMode(Mode::Build)]));
    }

    #[test]
    fn tab_is_inert_while_working_or_during_a_modal() {
        let mut m = Model {
            working: true,
            ..Model::default()
        };
        assert!(update(&mut m, key(KeyCode::Tab)).is_empty());
        assert_eq!(m.mode, Mode::Build, "no mode flip mid-turn");
    }

    fn with_plan_review() -> Model {
        Model {
            plan_review: Some(crate::model::PlanPrompt { request_id: 5 }),
            ..Model::default()
        }
    }

    #[test]
    fn plan_review_approve() {
        let mut m = with_plan_review();
        let cmds = update(&mut m, key(KeyCode::Char('a')));
        assert!(matches!(
            cmds.as_slice(),
            [Command::RespondPlan { request_id: 5, approved: true, feedback }] if feedback.is_empty()
        ));
        assert!(m.plan_review.is_none());
    }

    #[test]
    fn plan_review_request_changes_collects_feedback() {
        let mut m = with_plan_review();
        // 'r' enters feedback mode without resolving the review.
        assert!(update(&mut m, key(KeyCode::Char('r'))).is_empty());
        assert!(m.plan_feedback);
        assert!(m.plan_review.is_some());
        update(&mut m, key(KeyCode::Char('n')));
        update(&mut m, key(KeyCode::Char('o')));
        let cmds = update(&mut m, key(KeyCode::Enter));
        assert!(matches!(
            cmds.as_slice(),
            [Command::RespondPlan { request_id: 5, approved: false, feedback }] if feedback == "no"
        ));
        assert!(m.plan_review.is_none());
        assert!(!m.plan_feedback);
    }

    #[test]
    fn restore_replaces_transcript_and_clears_transient_state() {
        let mut m = with_input("half-typed");
        m.transcript.push(Entry::User("old".into()));
        m.selected = Some(0);
        m.scroll = 9;
        let restored = vec![
            Entry::User("resumed prompt".into()),
            Entry::Assistant("resumed reply".into()),
        ];
        let cmds = update(&mut m, Msg::Restore(restored.clone()));
        assert!(cmds.is_empty());
        assert_eq!(m.transcript, restored, "transcript is replaced wholesale");
        assert_eq!(m.selected, None);
        assert_eq!(m.scroll, 0);
        assert!(input_text(&m).is_empty(), "the editor is cleared");
    }

    #[test]
    fn plan_review_esc_keeps_planning() {
        let mut m = with_plan_review();
        let cmds = update(&mut m, key(KeyCode::Esc));
        assert!(matches!(
            cmds.as_slice(),
            [Command::RespondPlan { request_id: 5, approved: false, feedback }] if feedback.is_empty()
        ));
        assert!(m.plan_review.is_none());
    }
}
