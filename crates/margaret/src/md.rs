//! Render Markdown (CommonMark + GFM) into styled ratatui lines.
//!
//! The agent's prose is Markdown; the TUI renders it richly instead of dumping
//! raw asterisks and backticks. Parsing happens at **render time** (a pure
//! `(&str, &Theme) -> Vec<Line>`), which keeps the model plain data and copes
//! with streaming: [`markdown::to_mdast`] is lenient, so a half-written code
//! fence or list still parses into a sensible tree and degrades gracefully.
//!
//! Colours come from the active [`Theme`], so `/theme` re-skins rendered prose.
//! Every produced line starts with a leading "pad" span (`indent` spaces) so the
//! caller (the view) can prefix the `mg ` label uniformly and so list markers
//! can replace it. Block siblings are separated by blank lines; soft breaks
//! become spaces (the outer `Paragraph` widget wraps), hard breaks split lines.

use markdown::mdast::{AlignKind, Node};
use markdown::{ParseOptions, to_mdast};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// Parse `source` as GFM Markdown and render it to styled lines using `theme`.
///
/// On the (rare) parse error the raw text is returned line-by-line, so the user
/// always sees their content.
pub fn render(source: &str, theme: &Theme) -> Vec<Line<'static>> {
    let Ok(root) = to_mdast(source, &ParseOptions::gfm()) else {
        return source
            .split('\n')
            .map(|l| Line::from(l.to_string()))
            .collect();
    };

    let mut out = Vec::new();
    if let Some(children) = root.children() {
        Renderer { theme }.blocks(children, &mut out, 0);
    }
    trim_blank_edges(&mut out);
    out
}

/// Walks the Markdown AST, emitting themed lines.
struct Renderer<'a> {
    theme: &'a Theme,
}

impl Renderer<'_> {
    /// Render a sequence of block-level nodes, blank-line-separated.
    fn blocks(&self, nodes: &[Node], out: &mut Vec<Line<'static>>, indent: usize) {
        let mut first = true;
        for node in nodes {
            if !first {
                out.push(Line::from(""));
            }
            first = false;
            self.block(node, out, indent);
        }
    }

    /// Render one block-level node.
    fn block(&self, node: &Node, out: &mut Vec<Line<'static>>, indent: usize) {
        match node {
            Node::Heading(h) => {
                let style = Style::new()
                    .fg(self.theme.heading)
                    .add_modifier(Modifier::BOLD);
                let mut spans = vec![pad(indent)];
                spans.push(Span::styled(
                    format!("{} ", "#".repeat(h.depth as usize)),
                    style,
                ));
                spans.extend(self.inlines(&h.children, style));
                out.push(Line::from(spans));
            }
            Node::Paragraph(p) => out.extend(self.inline_lines(&p.children, Style::new(), indent)),
            Node::Code(c) => self.code_block(c.lang.as_deref(), &c.value, out, indent),
            Node::List(l) => self.list(&l.children, l.ordered, l.start.unwrap_or(1), out, indent),
            Node::Blockquote(b) => {
                let mut inner = Vec::new();
                self.blocks(&b.children, &mut inner, 0);
                let style = Style::new()
                    .fg(self.theme.fg_dim)
                    .add_modifier(Modifier::ITALIC);
                for line in inner {
                    let mut spans = vec![pad(indent), Span::styled("│ ", style)];
                    spans.extend(line.spans.into_iter().skip(1)); // drop inner pad
                    out.push(Line::from(spans));
                }
            }
            Node::Table(t) => self.table(&t.children, &t.align, out, indent),
            Node::ThematicBreak(_) => out.push(Line::from(vec![
                pad(indent),
                Span::styled("─".repeat(24), Style::new().fg(self.theme.fg_dim)),
            ])),
            // Anything else with block children: recurse; otherwise ignore.
            other => {
                if let Some(children) = other.children() {
                    self.blocks(children, out, indent);
                }
            }
        }
    }

    /// Render inline children into one-or-more lines, splitting on hard breaks.
    fn inline_lines(&self, nodes: &[Node], base: Style, indent: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let mut current = vec![pad(indent)];
        for node in nodes {
            if matches!(node, Node::Break(_)) {
                lines.push(Line::from(std::mem::replace(
                    &mut current,
                    vec![pad(indent)],
                )));
            } else {
                current.extend(self.inlines(std::slice::from_ref(node), base));
            }
        }
        lines.push(Line::from(current));
        lines
    }

    /// Convert inline nodes to styled spans, folding `base` with each mark.
    fn inlines(&self, nodes: &[Node], base: Style) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for node in nodes {
            match node {
                // Soft line breaks render as a space; the paragraph re-wraps.
                Node::Text(t) => spans.push(Span::styled(t.value.replace('\n', " "), base)),
                Node::Strong(s) => {
                    spans.extend(self.inlines(&s.children, base.add_modifier(Modifier::BOLD)))
                }
                Node::Emphasis(e) => {
                    spans.extend(self.inlines(&e.children, base.add_modifier(Modifier::ITALIC)))
                }
                Node::Delete(d) => spans
                    .extend(self.inlines(&d.children, base.add_modifier(Modifier::CROSSED_OUT))),
                Node::InlineCode(c) => spans.push(Span::styled(
                    c.value.clone(),
                    base.fg(self.theme.code_fg).bg(self.theme.code_bg),
                )),
                Node::Link(l) => {
                    let style = base.fg(self.theme.link).add_modifier(Modifier::UNDERLINED);
                    spans.extend(self.inlines(&l.children, style));
                }
                other => {
                    if let Some(children) = other.children() {
                        spans.extend(self.inlines(children, base));
                    }
                }
            }
        }
        spans
    }

    /// Render a fenced/indented code block: an optional dim language tag, then
    /// each line as a band set off from the prose.
    fn code_block(
        &self,
        lang: Option<&str>,
        value: &str,
        out: &mut Vec<Line<'static>>,
        indent: usize,
    ) {
        if let Some(lang) = lang.filter(|l| !l.is_empty()) {
            out.push(Line::from(vec![
                pad(indent),
                Span::styled(
                    lang.to_string(),
                    Style::new()
                        .fg(self.theme.fg_dim)
                        .add_modifier(Modifier::ITALIC),
                ),
            ]));
        }
        let style = Style::new().fg(self.theme.code_fg).bg(self.theme.code_bg);
        for line in value.split('\n') {
            out.push(Line::from(vec![
                pad(indent),
                // Pad with a space each side so the band isn't flush against text.
                Span::styled(format!(" {line} "), style),
            ]));
        }
    }

    /// Render a list. Ordered lists number from `start`; unordered use a bullet.
    /// Continuation lines align under the marker.
    fn list(
        &self,
        items: &[Node],
        ordered: bool,
        start: u32,
        out: &mut Vec<Line<'static>>,
        indent: usize,
    ) {
        let mut n = start;
        for item in items {
            let Node::ListItem(it) = item else { continue };
            let mut marker = if ordered {
                format!("{n}. ")
            } else {
                "• ".to_string()
            };
            if let Some(checked) = it.checked {
                marker.push_str(if checked { "[x] " } else { "[ ] " });
            }
            n += 1;

            let inner_indent = indent + marker.chars().count();
            let mut sub = Vec::new();
            self.blocks(&it.children, &mut sub, inner_indent);
            // Replace the first line's pad with `indent + marker` so the marker
            // leads and wrapped/continuation lines stay aligned under it.
            if let Some(first) = sub.first_mut()
                && let Some(lead) = first.spans.first_mut()
                && lead.content.chars().all(char::is_whitespace)
            {
                *lead = Span::styled(
                    format!("{}{marker}", " ".repeat(indent)),
                    Style::new().fg(self.theme.fg_dim),
                );
            }
            out.extend(sub);
        }
    }

    /// Render a GFM table: a bold header row, a rule, then body rows, with `│`
    /// column separators and per-column alignment. Column widths come from the
    /// widest (plain-text) cell.
    fn table(
        &self,
        rows: &[Node],
        align: &[AlignKind],
        out: &mut Vec<Line<'static>>,
        indent: usize,
    ) {
        let rows: Vec<&Vec<Node>> = rows
            .iter()
            .filter_map(|r| match r {
                Node::TableRow(tr) => Some(&tr.children),
                _ => None,
            })
            .collect();
        if rows.is_empty() {
            return;
        }

        let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
        let mut widths = vec![1usize; ncols];
        for row in &rows {
            for (c, cell) in row.iter().enumerate() {
                widths[c] = widths[c].max(
                    plain(cell.children().unwrap_or(&Vec::new()))
                        .chars()
                        .count(),
                );
            }
        }

        let dim = Style::new().fg(self.theme.fg_dim);
        for (r, row) in rows.iter().enumerate() {
            let header = r == 0;
            let base = if header {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            let mut spans = vec![pad(indent)];
            for (c, width) in widths.iter().enumerate() {
                if c > 0 {
                    spans.push(Span::styled(" │ ", dim));
                }
                let cell = row.get(c).and_then(|n| n.children());
                let text_w = cell.map_or(0, |ch| plain(ch).chars().count());
                let fill = width.saturating_sub(text_w);
                let kind = align.get(c).copied().unwrap_or(AlignKind::None);
                let (left, right) = pad_split(fill, kind);
                if left > 0 {
                    spans.push(Span::raw(" ".repeat(left)));
                }
                if let Some(ch) = cell {
                    spans.extend(self.inlines(ch, base));
                }
                if right > 0 {
                    spans.push(Span::raw(" ".repeat(right)));
                }
            }
            out.push(Line::from(spans));

            if header {
                let mut rule = vec![pad(indent)];
                for (c, w) in widths.iter().enumerate() {
                    if c > 0 {
                        rule.push(Span::styled("─┼─", dim));
                    }
                    rule.push(Span::styled("─".repeat(*w), dim));
                }
                out.push(Line::from(rule));
            }
        }
    }
}

/// A leading indentation span. Always present so `spans[0]` is uniform.
fn pad(indent: usize) -> Span<'static> {
    Span::raw(" ".repeat(indent))
}

/// Split `fill` padding into (left, right) for an alignment.
fn pad_split(fill: usize, kind: AlignKind) -> (usize, usize) {
    match kind {
        AlignKind::Right => (fill, 0),
        AlignKind::Center => (fill / 2, fill - fill / 2),
        _ => (0, fill), // Left / None
    }
}

/// Flatten inline nodes to plain text (for column-width measurement).
fn plain(nodes: &[Node]) -> String {
    let mut s = String::new();
    for node in nodes {
        match node {
            Node::Text(t) => s.push_str(&t.value.replace('\n', " ")),
            Node::InlineCode(c) => s.push_str(&c.value),
            other => {
                if let Some(children) = other.children() {
                    s.push_str(&plain(children));
                }
            }
        }
    }
    s
}

/// Drop leading and trailing blank lines so blocks sit flush in the transcript.
fn trim_blank_edges(lines: &mut Vec<Line<'static>>) {
    let is_blank = |l: &Line| l.spans.iter().all(|s| s.content.trim().is_empty());
    while lines.first().is_some_and(is_blank) {
        lines.remove(0);
    }
    while lines.last().is_some_and(is_blank) {
        lines.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use margaret_config::ThemeKind;

    fn render(source: &str) -> Vec<Line<'static>> {
        super::render(source, &Theme::for_kind(ThemeKind::Dark))
    }

    /// Concatenated plain text of a rendered line.
    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// First span across all lines whose content contains `needle`.
    fn span_with<'a>(lines: &'a [Line], needle: &str) -> &'a Span<'a> {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content.contains(needle))
            .expect("a span containing the needle")
    }

    #[test]
    fn bold_and_italic_set_modifiers() {
        let lines = render("normal **bold** and *italic*");
        assert!(
            span_with(&lines, "bold")
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            span_with(&lines, "italic")
                .style
                .add_modifier
                .contains(Modifier::ITALIC)
        );
        assert!(
            !span_with(&lines, "normal")
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn headings_are_bold_and_themed() {
        let lines = render("# Title");
        let span = span_with(&lines, "Title");
        assert!(span.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            span.style.fg,
            Some(Theme::for_kind(ThemeKind::Dark).heading)
        );
        assert_eq!(span_with(&lines, "#").content, "# ");
    }

    #[test]
    fn code_block_uses_theme_colours_and_lang_tag() {
        let theme = Theme::for_kind(ThemeKind::Dark);
        let lines = render("```rust\nlet x = 1;\n```");
        assert_eq!(text(&lines[0]).trim(), "rust");
        let code = span_with(&lines, "let x = 1;");
        assert_eq!(code.style.bg, Some(theme.code_bg));
        assert_eq!(code.style.fg, Some(theme.code_fg));
    }

    #[test]
    fn inline_code_is_styled() {
        let theme = Theme::for_kind(ThemeKind::Dark);
        let lines = render("call `foo()` now");
        assert_eq!(span_with(&lines, "foo()").style.bg, Some(theme.code_bg));
    }

    #[test]
    fn unordered_and_ordered_lists_get_markers() {
        let bullets = render("- one\n- two");
        assert!(bullets.iter().any(|l| text(l).starts_with("• one")));
        let numbered = render("1. first\n2. second");
        assert!(numbered.iter().any(|l| text(l).starts_with("1. first")));
        assert!(numbered.iter().any(|l| text(l).starts_with("2. second")));
    }

    #[test]
    fn table_renders_aligned_rows_with_a_rule() {
        let lines = render("| a | bb |\n| - | -- |\n| 1 | 2 |");
        assert!(
            span_with(&lines, "a")
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(lines.iter().any(|l| text(l).contains('─')));
        assert!(lines.iter().any(|l| text(l).contains('│')));
    }

    #[test]
    fn parse_is_lenient_with_partial_markdown() {
        let theme = Theme::for_kind(ThemeKind::Dark);
        let lines = render("text\n```rust\nlet x =");
        assert!(
            lines
                .iter()
                .flat_map(|l| &l.spans)
                .any(|s| s.style.bg == Some(theme.code_bg))
        );
    }

    #[test]
    fn theme_recolours_code() {
        let light = super::render("`x`", &Theme::for_kind(ThemeKind::Light));
        let dark = super::render("`x`", &Theme::for_kind(ThemeKind::Dark));
        let bg = |ls: &[Line]| {
            ls.iter()
                .flat_map(|l| l.spans.clone())
                .find(|s| s.content == "x")
                .unwrap()
                .style
                .bg
        };
        assert_ne!(bg(&light), bg(&dark));
    }
}
