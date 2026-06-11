//! The **view**: render the model. A pure function of `&Model` — it reads
//! state and draws, never mutates. All colours come from `model.theme`.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use margaret_protocol::session::{AskFormat, Mode};

use crate::model::{Entry, InputPrompt, Model};
use crate::theme::Theme;

/// Most option rows a `select`/`multiselect` question shows before the rest are
/// clipped (the bottom region can't grow without bound).
const MAX_OPTION_ROWS: u16 = 10;
/// Most text rows the prompt editor grows to before it scrolls internally.
const MAX_INPUT_ROWS: u16 = 12;

/// Height (rows) the bottom region needs for the current model. Fixed at 3 for
/// the approval / confirm / plan-decision prompts; a question line plus option
/// rows for `select`/`multiselect`; otherwise the prompt editor, which grows
/// vertically with its line count (capped at [`MAX_INPUT_ROWS`], then scrolls).
pub fn input_height(model: &Model) -> u16 {
    if model.approval.is_some() {
        return 3;
    }
    if let Some(p) = &model.question {
        return match p.format {
            AskFormat::Select | AskFormat::Multiselect => {
                let options = (p.options.len() as u16).min(MAX_OPTION_ROWS);
                2 + 1 + options.max(1) // borders + question line + option rows
            }
            AskFormat::Confirm => 3,
            AskFormat::Text => editor_rows(model), // typed answer grows
        };
    }
    if model.plan_review.is_some() && !model.plan_feedback {
        return 3; // the approve / request-changes prompt is one line
    }
    // The main prompt editor, or the plan-review change-request editor.
    editor_rows(model)
}

/// Rows for the growing prompt editor: borders plus its line count, capped.
fn editor_rows(model: &Model) -> u16 {
    let lines = (model.input.lines().len() as u16).clamp(1, MAX_INPUT_ROWS);
    2 + lines
}

/// Split `area` into (transcript, optional logs, input) regions. Shared by the
/// view and the runtime (which measures the transcript viewport to clamp the
/// scroll offset), so the layout is defined exactly once. `input_rows` is the
/// height the bottom region needs (see [`input_height`]).
pub fn layout(area: Rect, show_logs: bool, input_rows: u16) -> (Rect, Option<Rect>, Rect) {
    let [main, input] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(input_rows)]).areas(area);
    if show_logs {
        let [transcript, logs] =
            Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(main);
        (transcript, Some(logs), input)
    } else {
        (main, None, input)
    }
}

/// Render the transcript, optional log pane, and the input/approval box.
pub fn view(frame: &mut Frame, model: &Model) {
    let theme = &model.theme;
    // Paint the whole surface with the theme background first.
    frame.render_widget(Block::new().style(Style::new().bg(theme.bg)), frame.area());

    let (transcript_area, logs_area, input_area) =
        layout(frame.area(), model.show_logs, input_height(model));
    if let Some(logs_area) = logs_area {
        draw_logs(frame, model, logs_area);
    }
    draw_transcript(frame, model, transcript_area);

    let base = Style::new().bg(theme.bg).fg(theme.fg);
    let title_style = Style::new().fg(theme.fg).add_modifier(Modifier::BOLD);

    if model.plan_review.is_some() {
        draw_plan_review(frame, theme, model.plan_feedback, &model.input, input_area);
        return;
    }

    if let Some(question) = &model.question {
        draw_question(frame, theme, question, &model.input, input_area);
        return;
    }

    if let Some(approval) = &model.approval {
        let body = format!(
            "{} {}({})",
            approval.risk, approval.tool, approval.arguments
        );
        let prompt = Paragraph::new(body)
            .style(base)
            .block(
                Block::bordered()
                    .title(Span::styled(" approve tool? · [y]es / [n]o ", title_style))
                    .border_style(Style::new().fg(theme.border_focus)),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(prompt, input_area);
        return;
    }

    let (status, status_color) = if model.working {
        ("working…", theme.status_running)
    } else {
        ("ready", theme.status_ok)
    };
    // Mode banner: PLAN is highlighted so it's obvious the agent won't edit.
    let (mode_label, mode_color) = match model.mode {
        Mode::Plan => ("PLAN", theme.status_running),
        Mode::Build => ("BUILD", theme.status_ok),
    };
    let title = Line::from(vec![
        Span::styled(" prompt · ", title_style),
        Span::styled(
            mode_label,
            Style::new().fg(mode_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" · ", title_style),
        Span::styled(status, Style::new().fg(status_color)),
        Span::styled(" · Tab mode · Ctrl+L logs · Esc quit ", title_style),
    ]);
    draw_editor(frame, theme, title, &model.input, theme.border, input_area);
}

/// Draw a bordered box with `title` and render the prompt editor (which draws
/// its own cursor) into the inner area. Shared by the main prompt, the `ask`
/// text answer, and the plan-review change request.
fn draw_editor(
    frame: &mut Frame,
    theme: &Theme,
    title: Line,
    input: &ratatui_textarea::TextArea<'static>,
    border: ratatui::style::Color,
    area: Rect,
) {
    let block = Block::bordered()
        .title(title)
        .border_style(Style::new().fg(border))
        .style(Style::new().bg(theme.bg));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(input, inner);
}

/// Build the transcript as styled lines (see [`transcript_lines_with_owners`]).
pub fn transcript_lines(model: &Model) -> Vec<Line<'static>> {
    transcript_lines_with_owners(model).0
}

/// Build the transcript lines *and* a parallel map from each line to the
/// transcript entry index it belongs to (`None` for blank separators).
///
/// Each entry is its own block, separated by a blank line, so assistant prose
/// and tool activity never run together. Assistant text is rendered as Markdown
/// (see [`crate::md`]); user text and tool blocks are literal. The owners map
/// lets the runtime resolve a mouse click to the message under it.
pub fn transcript_lines_with_owners(model: &Model) -> (Vec<Line<'static>>, Vec<Option<usize>>) {
    let theme = &model.theme;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut owners: Vec<Option<usize>> = Vec::new();
    for (idx, entry) in model.transcript.iter().enumerate() {
        if !lines.is_empty() {
            lines.push(Line::from("")); // blank separator between blocks
            owners.push(None);
        }
        let start = lines.len();
        match entry {
            Entry::User(text) => push_labeled(
                &mut lines,
                "you ",
                text,
                Style::new().fg(theme.user).add_modifier(Modifier::BOLD),
            ),
            Entry::Assistant(text) => {
                let mut rendered = crate::md::render(text, theme);
                prefix_label(&mut rendered, "mg  ", Style::new().fg(theme.assistant));
                lines.extend(rendered);
            }
            Entry::Reasoning(text) => {
                // Dim + italic for the whole block (label and body), so reasoning
                // reads as secondary to the answer.
                let style = Style::new().fg(theme.fg_dim).add_modifier(Modifier::ITALIC);
                let indent = "    ";
                for (i, segment) in text.split('\n').enumerate() {
                    let prefix = if i == 0 { "··· " } else { indent };
                    lines.push(Line::from(vec![
                        Span::styled(prefix.to_string(), style),
                        Span::styled(segment.to_string(), style),
                    ]));
                }
            }
            Entry::Tool {
                tool,
                arguments,
                result,
                is_error,
            } => push_tool_block(
                &mut lines,
                theme,
                tool,
                arguments,
                result.as_deref(),
                *is_error,
            ),
            Entry::Plan(text) => {
                // The proposed plan, rendered as Markdown under a labelled header.
                let accent = Style::new()
                    .fg(theme.status_running)
                    .add_modifier(Modifier::BOLD);
                lines.push(Line::styled("▣ plan".to_string(), accent));
                let mut rendered = crate::md::render(text, theme);
                prefix_label(&mut rendered, "    ", accent);
                lines.extend(rendered);
            }
        }
        // Highlight the message selected for retry.
        if model.selected == Some(idx) {
            let hi = Style::new().bg(theme.selection_bg);
            for line in &mut lines[start..] {
                line.style = line.style.patch(hi);
            }
        }
        owners.resize(lines.len(), Some(idx));
    }
    (lines, owners)
}

/// Resolve a terminal click at `row` (absolute) to the transcript entry under
/// it, accounting for the layout, borders, and current scroll. `None` if the
/// click is outside the transcript or on a blank separator.
pub fn entry_at_click(model: &Model, area: Rect, row: u16) -> Option<usize> {
    let (transcript_area, _, _) = layout(area, model.show_logs, input_height(model));
    let inner_top = transcript_area.y + 1; // skip the top border
    let viewport = transcript_viewport(transcript_area);
    let rel = row.checked_sub(inner_top)?;
    if rel >= viewport {
        return None;
    }

    let (lines, owners) = transcript_lines_with_owners(model);
    let max = (lines.len() as u16).saturating_sub(viewport);
    let offset = max.saturating_sub(model.scroll);
    let content_line = offset as usize + rel as usize;
    owners.get(content_line).copied().flatten()
}

/// The inner (border-excluded) height of a transcript pane of the given size.
pub fn transcript_viewport(area: Rect) -> u16 {
    area.height.saturating_sub(2)
}

/// Render the conversation transcript. The scroll offset is `model.scroll` lines
/// *up from the bottom*, so `0` pins to the latest (auto-scroll).
fn draw_transcript(frame: &mut Frame, model: &Model, area: Rect) {
    let theme = &model.theme;
    let lines = transcript_lines(model);

    let viewport = transcript_viewport(area);
    let max = (lines.len() as u16).saturating_sub(viewport);
    let offset = max.saturating_sub(model.scroll);
    let title_style = Style::new().fg(theme.fg).add_modifier(Modifier::BOLD);
    let transcript = Paragraph::new(lines)
        .style(Style::new().bg(theme.bg).fg(theme.fg))
        .block(
            Block::bordered()
                .title(Span::styled(" margaret ", title_style))
                .border_style(Style::new().fg(theme.border)),
        )
        .wrap(Wrap { trim: false })
        .scroll((offset, 0));
    frame.render_widget(transcript, area);
}

/// Prefix already-rendered lines (e.g. Markdown) with a label: the label leads
/// the first line, continuation lines are indented to align under it.
fn prefix_label(lines: &mut [Line], label: &str, label_style: Style) {
    let indent = " ".repeat(label.chars().count());
    for (i, line) in lines.iter_mut().enumerate() {
        let lead = if i == 0 {
            Span::styled(label.to_string(), label_style)
        } else {
            Span::raw(indent.clone())
        };
        line.spans.insert(0, lead);
    }
}

/// Push `text` as labeled lines: the label leads the first line, continuation
/// lines are indented to align under it. Splits on `\n` into real lines.
fn push_labeled(lines: &mut Vec<Line>, label: &str, text: &str, label_style: Style) {
    let indent = " ".repeat(label.chars().count());
    for (i, segment) in text.split('\n').enumerate() {
        let prefix = if i == 0 { label } else { indent.as_str() };
        lines.push(Line::from(vec![
            Span::styled(prefix.to_string(), label_style),
            Span::raw(segment.to_string()),
        ]));
    }
}

/// Push a tool-activity block: a `⚙ tool(args)` header in the theme's tool
/// colour, then the result (error colour if it failed), indented under it.
fn push_tool_block(
    lines: &mut Vec<Line>,
    theme: &Theme,
    tool: &str,
    arguments: &str,
    result: Option<&str>,
    is_error: bool,
) {
    let tool_style = Style::new().fg(theme.tool);
    lines.push(Line::styled(format!("⚙ {tool}({arguments})"), tool_style));
    let result_style = if is_error {
        Style::new().fg(theme.status_error)
    } else {
        tool_style
    };
    match result {
        Some(content) => {
            for segment in content.split('\n') {
                lines.push(Line::styled(format!("  ↳ {segment}"), result_style));
            }
        }
        None => lines.push(Line::styled("  ↳ …", tool_style)),
    }
}

/// Render a pending question (`ask` tool) into the bottom region, one layout per
/// format. `input` is the live `text`-format answer editor (`model.input`).
fn draw_question(
    frame: &mut Frame,
    theme: &Theme,
    q: &InputPrompt,
    input: &ratatui_textarea::TextArea<'static>,
    area: Rect,
) {
    let base = Style::new().bg(theme.bg).fg(theme.fg);
    let title_style = Style::new().fg(theme.fg).add_modifier(Modifier::BOLD);
    let border = Style::new().fg(theme.border_focus);

    match q.format {
        AskFormat::Text => {
            let title = Line::from(vec![
                Span::styled(format!(" {} · ", q.question), title_style),
                Span::styled("Enter to answer · Esc to skip ", title_style),
            ]);
            draw_editor(frame, theme, title, input, theme.border_focus, area);
        }
        AskFormat::Confirm => {
            let title = Span::styled(format!(" {} · [y]es / [n]o ", q.question), title_style);
            let widget = Paragraph::new("")
                .style(base)
                .block(Block::bordered().title(title).border_style(border));
            frame.render_widget(widget, area);
        }
        AskFormat::Select | AskFormat::Multiselect => {
            let multi = matches!(q.format, AskFormat::Multiselect);
            let hint = if multi {
                "↑/↓ · Space · Enter · Esc to skip "
            } else {
                "↑/↓ · Enter · Esc to skip "
            };
            let lines: Vec<Line> = q
                .options
                .iter()
                .enumerate()
                .map(|(i, option)| {
                    let cursor = i == q.cursor;
                    let marker = if cursor { "▸ " } else { "  " };
                    let label = if multi {
                        let checked = q.chosen.get(i).copied().unwrap_or(false);
                        format!("{marker}[{}] {option}", if checked { "x" } else { " " })
                    } else {
                        format!("{marker}{option}")
                    };
                    let style = if cursor {
                        base.bg(theme.selection_bg)
                    } else {
                        base
                    };
                    Line::from(Span::styled(label, style))
                })
                .collect();
            let title = Line::from(vec![
                Span::styled(format!(" {} · ", q.question), title_style),
                Span::styled(hint, title_style),
            ]);
            let widget = Paragraph::new(lines)
                .style(base)
                .block(Block::bordered().title(title).border_style(border));
            frame.render_widget(widget, area);
        }
    }
}

/// Render the plan-review controls into the bottom region. Either the
/// approve/request-changes prompt, or (while `feedback`) an editor for the
/// change request. The plan itself is shown as a block in the transcript.
fn draw_plan_review(
    frame: &mut Frame,
    theme: &Theme,
    feedback: bool,
    input: &ratatui_textarea::TextArea<'static>,
    area: Rect,
) {
    let base = Style::new().bg(theme.bg).fg(theme.fg);
    let title_style = Style::new().fg(theme.fg).add_modifier(Modifier::BOLD);
    let border = Style::new().fg(theme.border_focus);

    if feedback {
        let title = Line::from(Span::styled(
            " request changes · Enter to send · Esc back ",
            title_style,
        ));
        draw_editor(frame, theme, title, input, theme.border_focus, area);
    } else {
        let title = Span::styled(
            " approve plan? · [a]pprove · [r]equest changes · Esc keep planning ",
            title_style,
        );
        let widget = Paragraph::new("")
            .style(base)
            .block(Block::bordered().title(title).border_style(border));
        frame.render_widget(widget, area);
    }
}

/// Render the log pane (tail of captured stderr) into `area`.
fn draw_logs(frame: &mut Frame, model: &Model, area: Rect) {
    let theme = &model.theme;
    let lines: Vec<Line> = model
        .logs
        .iter()
        .map(|line| Line::from(Span::styled(line.clone(), Style::new().fg(theme.fg_dim))))
        .collect();

    let viewport = area.height.saturating_sub(2);
    let scroll = (lines.len() as u16).saturating_sub(viewport);
    let title_style = Style::new().fg(theme.fg).add_modifier(Modifier::BOLD);
    let logs = Paragraph::new(lines)
        .style(Style::new().bg(theme.bg))
        .block(
            Block::bordered()
                .title(Span::styled(" logs · Ctrl+L to hide ", title_style))
                .border_style(Style::new().fg(theme.border)),
        )
        .scroll((scroll, 0));
    frame.render_widget(logs, area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_at_click_maps_rows_to_messages() {
        // Two single-line user blocks → lines: [user a], [sep], [user b].
        let model = Model {
            transcript: vec![Entry::User("a".into()), Entry::User("b".into())],
            ..Model::default()
        };
        // Tall enough that nothing scrolls (offset 0); transcript inner top = y 1.
        let area = Rect::new(0, 0, 40, 20);

        assert_eq!(entry_at_click(&model, area, 1), Some(0)); // first content row
        assert_eq!(entry_at_click(&model, area, 2), None); // the blank separator
        assert_eq!(entry_at_click(&model, area, 3), Some(1)); // second message
        assert_eq!(entry_at_click(&model, area, 0), None); // the border
        assert_eq!(entry_at_click(&model, area, 200), None); // outside the pane
    }
}
