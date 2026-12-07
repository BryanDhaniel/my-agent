//! Everything that turns state into terminal lines.

use std::sync::LazyLock;
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use regex::Regex;
use unicode_width::UnicodeWidthChar;

use super::app::{App, KeyEntry, PendingPermission, Picker, effort_glyph};
use super::commands::suggest;
use super::theme::{self, INDENT, paper_width, wrap_paper};
use super::view::{Role, ToolStatus, ToolView, ViewEntry, ellipsize};
use crate::permissions::PermissionMode;

type L = Line<'static>;

const VERBOSE_MAX_LINES: usize = 40;

fn pad(n: usize) -> Span<'static> {
    Span::raw(" ".repeat(n))
}

fn rule(width: usize) -> L {
    Line::styled("─".repeat(width), theme::faint())
}

/// Break a styled line into rows no wider than `width` columns.
fn hard_wrap(line: L, width: usize) -> Vec<L> {
    if line.width() <= width || width == 0 {
        return vec![line];
    }
    let mut rows = vec![Line::default()];
    let mut used = 0;
    for span in line.spans {
        let mut chunk = String::new();
        for c in span.content.chars() {
            let w = c.width().unwrap_or(0);
            if used + w > width {
                rows.last_mut()
                    .unwrap()
                    .spans
                    .push(Span::styled(std::mem::take(&mut chunk), span.style));
                rows.push(Line::default());
                used = 0;
            }
            chunk.push(c);
            used += w;
        }
        rows.last_mut()
            .unwrap()
            .spans
            .push(Span::styled(chunk, span.style));
    }
    rows
}

static INLINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*[^*]+\*\*|`[^`]+`").unwrap());
static QUOTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*>\s?(.*)$").unwrap());
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#{1,6}\s+(.*)$").unwrap());
static LIST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)([-*]|\d+\.)\s+(.*)$").unwrap());
static FENCE_LANG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9+#-]*$").unwrap());

/// `**bold**` and `` `code` `` inside one line of prose.
fn inline_spans(text: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut last = 0;
    for m in INLINE.find_iter(text) {
        if m.start() > last {
            spans.push(Span::raw(text[last..m.start()].to_string()));
        }
        let s = m.as_str();
        spans.push(if s.starts_with("**") {
            Span::styled(s[2..s.len() - 2].to_string(), theme::strong())
        } else {
            Span::styled(s.to_string(), theme::faint())
        });
        last = m.end();
    }
    if last < text.len() {
        spans.push(Span::raw(text[last..].to_string()));
    }
    spans
}

/// `---`, `***`, `___` (three or more, spaces allowed between).
fn is_hr(line: &str) -> bool {
    let marks: Vec<char> = line.chars().filter(|c| !c.is_whitespace()).collect();
    marks.len() >= 3 && matches!(marks[0], '-' | '*' | '_') && marks.iter().all(|&c| c == marks[0])
}

/// Hand-rolled markdown subset: fences, headings, nested lists, quotes,
/// rules, **bold**, `code`. A stream that ends inside an open fence renders
/// as a live code block.
pub fn markdown_lines(text: &str, width: usize) -> Vec<L> {
    let parts: Vec<&str> = text.split("```").collect();
    let mut out = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        // Odd parts are inside a fence, including a still-open one mid-stream.
        let is_code = i % 2 == 1;
        if !is_code {
            prose_lines(part, width, &mut out);
            continue;
        }
        let mut lines: Vec<&str> = part.split('\n').collect();
        if lines.first().is_some_and(|l| FENCE_LANG.is_match(l.trim())) {
            lines.remove(0);
        }
        while lines.last() == Some(&"") {
            lines.pop();
        }
        out.push(rule(width));
        for line in lines {
            for wrapped in wrap_paper(&line.replace('\t', "  "), width.saturating_sub(INDENT)) {
                out.push(Line::from(vec![
                    pad(INDENT),
                    Span::styled(wrapped, theme::faint()),
                ]));
            }
        }
        out.push(rule(width));
    }
    out
}

fn prose_lines(text: &str, width: usize, out: &mut Vec<L>) {
    for raw in text.split('\n') {
        let line = raw.trim_end();
        if line.trim().is_empty() {
            out.push(Line::default());
        } else if is_hr(line) {
            out.extend([Line::default(), rule(width), Line::default()]);
        } else if let Some(q) = QUOTE.captures(line) {
            for chunk in wrap_paper(&q[1], width.saturating_sub(4).max(1)) {
                out.push(Line::from(vec![
                    pad(INDENT + 2),
                    Span::styled(chunk, theme::faint()),
                ]));
            }
        } else if let Some(h) = HEADING.captures(line) {
            out.extend([
                Line::default(),
                Line::styled(format!("━━ {}", &h[1]), theme::strong()),
                Line::default(),
            ]);
        } else {
            let (prefix, content) = match LIST.captures(line) {
                Some(m) => {
                    let level = m[1].len() / 2;
                    let marker = if matches!(&m[2], "-" | "*") {
                        theme::BULLET
                    } else {
                        &m[2]
                    };
                    (format!("{}{marker} ", "  ".repeat(level)), m[3].to_string())
                }
                None => (String::new(), line.to_string()),
            };
            let prefix_width = prefix.chars().count();
            let chunks = wrap_paper(&content, width.saturating_sub(prefix_width + 4).max(20));
            for (ci, chunk) in chunks.into_iter().enumerate() {
                let lead = if ci == 0 {
                    prefix.clone()
                } else {
                    " ".repeat(prefix_width)
                };
                let mut spans = vec![Span::raw(lead)];
                spans.extend(inline_spans(&chunk));
                out.push(Line::from(spans));
            }
        }
    }
}

/// Split "arg · result" into its two halves.
fn split_detail(detail: &str) -> (&str, Option<&str>) {
    match detail.split_once(" · ") {
        Some((arg, result)) => (arg, Some(result)),
        None => (detail, None),
    }
}

/// The call rides `⏺`, its result rides `⎿` on the rail below.
fn tool_lines(tool: &ToolView, width: usize, verbose: bool) -> Vec<L> {
    let mark_style = match tool.status {
        ToolStatus::Running => theme::warn(),
        ToolStatus::Denied => theme::error(),
        ToolStatus::Done => theme::ok(),
    };
    let (arg, result) = split_detail(&tool.detail);
    let mut call = vec![
        pad(INDENT),
        Span::styled(format!("{} ", theme::TOOL_CALL), mark_style),
        Span::styled(tool.tool_name.clone(), theme::strong()),
    ];
    if !arg.is_empty() {
        call.extend([
            Span::styled("(", theme::rail()),
            Span::styled(arg.to_string(), theme::arg()),
            Span::styled(")", theme::rail()),
        ]);
    }
    let result_text = match (tool.status, result) {
        (ToolStatus::Running, _) => "running…".to_string(),
        (_, Some(r)) => r.to_string(),
        (_, None) => tool.detail.clone(),
    };
    let result_style = if tool.status == ToolStatus::Denied {
        theme::error()
    } else {
        theme::dim()
    };
    let mut lines = vec![
        Line::from(call),
        Line::from(vec![
            pad(INDENT),
            Span::styled(format!("  {} ", theme::TOOL_RESULT), theme::rail()),
            Span::styled(result_text, result_style),
        ]),
    ];
    if let Some(output) = tool.output.as_deref().filter(|o| verbose && !o.is_empty()) {
        let all: Vec<&str> = output.split('\n').collect();
        let tail = all[all.len().saturating_sub(VERBOSE_MAX_LINES)..].join("\n");
        for line in wrap_paper(&tail, width.saturating_sub(INDENT * 2)) {
            lines.push(Line::from(vec![
                pad(INDENT * 2),
                Span::styled(line, theme::dim()),
            ]));
        }
    }
    lines
}

pub fn entry_lines(entry: &ViewEntry, width: usize, verbose: bool) -> Vec<L> {
    match entry {
        ViewEntry::Message {
            role: Role::User,
            content,
        } => wrap_paper(content, width.saturating_sub(2))
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                let lead = if i == 0 {
                    format!("{} ", theme::PROMPT)
                } else {
                    "  ".into()
                };
                Line::from(vec![
                    Span::styled(lead, theme::strong()),
                    Span::styled(line, theme::strong()),
                ])
            })
            .collect(),
        ViewEntry::Message {
            role: Role::Assistant,
            content,
        } => markdown_lines(content, width),
        ViewEntry::Notice(text) => vec![Line::from(vec![
            pad(INDENT),
            Span::styled(format!("{} {text}", theme::NOTICE), theme::dim()),
        ])],
        ViewEntry::Tool(tool) => tool_lines(tool, width, verbose),
        ViewEntry::Panel { title, rows } => {
            let mut lines = vec![Line::from(vec![
                pad(INDENT),
                Span::styled(title.clone(), theme::strong()),
            ])];
            if rows.is_empty() {
                lines.push(Line::from(vec![
                    pad(INDENT),
                    Span::styled("none", theme::dim()),
                ]));
                return lines;
            }
            lines.push(Line::default());
            let label_width = rows
                .iter()
                .map(|r| r.label.chars().count())
                .max()
                .unwrap_or(0);
            for row in rows {
                let detail_width = width.saturating_sub(label_width + INDENT + 2).max(20);
                let detail = wrap_paper(&row.detail, detail_width)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                lines.push(Line::from(vec![
                    pad(INDENT),
                    Span::styled(
                        format!("{:<w$}", row.label, w = label_width + 2),
                        theme::accent(),
                    ),
                    Span::raw(detail),
                ]));
            }
            lines
        }
    }
}

const LOGO_BITS: [&str; 5] = [
    "000111111111111000",
    "000110111111011000",
    "011111111111111110",
    "000111111111111000",
    "000010100001010000",
];

fn fit(text: &str, width: usize) -> String {
    text.chars().take(width).collect()
}

/// The welcome frame: brand in the top border, identity and logo on the
/// left, tips on the right.
pub fn header_lines(width: usize, max_rows: usize, model: &str, cwd: &str) -> Vec<L> {
    let inner = width.saturating_sub(7).max(12);
    let left_width = (inner * 45 / 100).max(6);
    let right_width = inner.saturating_sub(left_width).max(6);

    let mut identity = vec!["Welcome back!".to_string()];
    identity.extend(LOGO_BITS.iter().map(|row| {
        row.chars()
            .map(|b| if b == '1' { '█' } else { ' ' })
            .collect()
    }));
    identity.extend([model.to_string(), cwd.to_string()]);
    let right = [
        "Tips for getting started",
        "Ask for a change, or / for commands",
        "/model or /provider to switch models",
        "shift+tab cycles the permission mode",
    ];

    let title = format!("─ my-agent {} ", env!("CARGO_PKG_VERSION"));
    let top_fill = width.saturating_sub(2 + title.chars().count());
    let mut lines = vec![Line::styled(
        format!("┌{title}{}┐", "─".repeat(top_fill)),
        theme::accent(),
    )];
    let height = identity.len().max(right.len()).min(max_rows.max(3));
    for i in 0..height {
        let left = identity.get(i).map(|l| {
            let t = fit(l, left_width);
            format!("{}{t}", " ".repeat((left_width - t.chars().count()) / 2))
        });
        let left_style = if i == 0 {
            theme::strong()
        } else {
            theme::dim()
        };
        let right_style = if i == 0 {
            theme::accent()
        } else {
            theme::body()
        };
        lines.push(Line::from(vec![
            Span::styled("│ ", theme::accent()),
            Span::styled(
                format!("{:<left_width$}", left.unwrap_or_default()),
                left_style,
            ),
            Span::styled(" │ ", theme::accent()),
            Span::styled(
                format!(
                    "{:<right_width$}",
                    fit(right.get(i).unwrap_or(&""), right_width)
                ),
                right_style,
            ),
            Span::styled(" │", theme::accent()),
        ]));
    }
    lines.push(Line::styled(
        format!("└{}┘", "─".repeat(width.saturating_sub(2))),
        theme::accent(),
    ));
    lines
}

fn thinking_line(since: Instant) -> L {
    let elapsed = since.elapsed();
    let glyph =
        theme::THINK_FRAMES[(elapsed.as_millis() / 110) as usize % theme::THINK_FRAMES.len()];
    let verb = theme::THINK_VERBS[(elapsed.as_millis() / 5200) as usize % theme::THINK_VERBS.len()];
    Line::from(vec![
        pad(INDENT),
        Span::styled(format!("{glyph} {verb}… "), theme::accent()),
        Span::styled(
            format!("({}s · esc to interrupt)", elapsed.as_secs()),
            theme::dim(),
        ),
    ])
}

/// Masked: only the length of the key is ever drawn.
fn key_entry_lines(entry: &KeyEntry) -> Vec<L> {
    let name = entry.provider.definition().name;
    let mut lines = vec![
        Line::from(vec![
            pad(INDENT),
            Span::styled(format!("Enter API key — {name}"), theme::strong()),
        ]),
        Line::default(),
        Line::from(vec![
            pad(INDENT),
            Span::styled(format!("{} ", theme::PROMPT), theme::accent()),
            Span::raw("•".repeat(entry.value.chars().count())),
        ]),
    ];
    if let Some(error) = &entry.error {
        lines.push(Line::from(vec![
            pad(INDENT),
            Span::styled(error.clone(), theme::error()),
        ]));
    }
    lines.push(Line::from(vec![
        pad(INDENT),
        Span::styled(
            " enter save · esc cancel · stored in ~/.my-agent/credentials.json",
            theme::faint(),
        ),
    ]));
    lines
}

fn picker_lines(picker: &Picker) -> Vec<L> {
    let label_width = picker
        .items
        .iter()
        .map(|i| i.label.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines = vec![
        Line::from(vec![
            pad(INDENT),
            Span::styled(picker.title.clone(), theme::strong()),
        ]),
        Line::default(),
    ];
    for (i, item) in picker.items.iter().enumerate() {
        let active = i == picker.selected;
        let (lead_style, detail_style) = if active {
            (theme::accent(), theme::strong())
        } else {
            (theme::dim(), theme::dim())
        };
        let caret = if active {
            format!("{} ", theme::PROMPT)
        } else {
            "  ".into()
        };
        lines.push(Line::from(vec![
            pad(INDENT),
            Span::styled(
                format!("{caret}{:<w$}", item.label, w = label_width + 2),
                lead_style,
            ),
            Span::styled(item.detail.clone(), detail_style),
        ]));
    }
    lines.push(Line::from(vec![
        pad(INDENT),
        Span::styled(" ↑↓ select · enter confirm · esc cancel", theme::faint()),
    ]));
    lines
}

/// A frame with the tool name in its top edge, the request inside, then a
/// numbered choice list.
fn permission_lines(pending: &PendingPermission, width: usize) -> Vec<L> {
    let w = width.max(20);
    let inner = w - 4;
    let label = format!("─ {} ", pending.request.tool_name);
    let mut lines = vec![Line::styled(
        format!(
            "┌{label}{}┐",
            "─".repeat(w.saturating_sub(2 + label.chars().count()))
        ),
        theme::accent(),
    )];
    for row in [
        pending.request.summary.as_str(),
        "",
        "Do you want to proceed?",
    ] {
        for chunk in wrap_paper(row, inner) {
            lines.push(Line::raw(format!("│ {chunk:<inner$} │")));
        }
    }
    lines.push(Line::styled(
        format!("└{}┘", "─".repeat(w - 2)),
        theme::accent(),
    ));
    lines.push(Line::default());
    for (i, option) in pending.options().iter().enumerate() {
        let active = i == pending.selected;
        lines.push(Line::from(vec![
            pad(INDENT),
            Span::styled(
                if active {
                    format!("{} ", theme::PROMPT)
                } else {
                    "  ".into()
                },
                if active {
                    theme::accent()
                } else {
                    theme::rail()
                },
            ),
            Span::styled(
                format!("{}. {option}", i + 1),
                if active {
                    theme::strong()
                } else {
                    theme::dim()
                },
            ),
        ]));
    }
    let always = if pending.request.rule_key.is_some() {
        " · a always"
    } else {
        ""
    };
    lines.push(Line::from(vec![
        pad(INDENT),
        Span::styled(
            format!(" ↑↓ move · enter choose · y yes · n no{always}"),
            theme::faint(),
        ),
    ]));
    lines
}

fn mode_line(mode: PermissionMode) -> L {
    let (glyph, label, color, hint) = match mode {
        PermissionMode::Auto => (
            "⏵⏵",
            "auto mode on",
            theme::WARN,
            "auto-approves tools · shift+tab to change",
        ),
        PermissionMode::Manual => (
            "⏸",
            "manual mode on",
            theme::GRAY,
            "asks before mutating tools · shift+tab to change",
        ),
        PermissionMode::Plan => (
            "⏸",
            "plan mode on",
            theme::PLAN,
            "read-only, propose a plan · shift+tab to change",
        ),
    };
    Line::from(vec![
        Span::styled(format!("{glyph} {label} "), Style::new().fg(color)),
        Span::styled(hint, theme::dim()),
    ])
}

/// The composer, with the effort chip above and the mode line below.
/// Returns the lines and the cursor position (row, column) inside them.
fn composer_lines(app: &App, width: usize) -> (Vec<L>, (usize, usize)) {
    let chip = format!("{} {} · /effort", effort_glyph(app.effort), app.effort);
    let mut lines = vec![
        Line::from(vec![
            pad(width.saturating_sub(chip.chars().count() + 1)),
            Span::styled(chip, theme::dim()),
        ]),
        rule(width),
    ];
    let prompt = format!("{} ", theme::PROMPT);
    let room = width.saturating_sub(2).max(1);
    // Newlines from a paste show as ↵ so the input stays on one row.
    let shown: Vec<char> = app
        .input
        .chars()
        .map(|c| if c == '\n' { '↵' } else { c })
        .collect();
    // Scroll horizontally so the cursor stays visible.
    let start = app.cursor.saturating_sub(room - 1);
    let visible: String = shown[start.min(shown.len())..].iter().take(room).collect();
    let before_cursor: usize = shown[start.min(shown.len())..app.cursor.min(shown.len())]
        .iter()
        .map(|c| c.width().unwrap_or(0))
        .sum();
    let text = if app.input.is_empty() {
        Span::styled("Ask a question, or / for commands", theme::faint())
    } else {
        Span::raw(visible)
    };
    let cursor = (lines.len(), 2 + before_cursor);
    lines.push(Line::from(vec![
        Span::styled(prompt, theme::strong()),
        text,
    ]));
    lines.push(rule(width));
    lines.push(mode_line(app.mode));
    (lines, cursor)
}

const MAX_SUGGESTIONS: usize = 8;

fn suggestion_lines(app: &App, width: usize) -> Vec<L> {
    let suggestions = suggest(&app.input, &app.skills);
    if suggestions.is_empty() {
        return Vec::new();
    }
    let name_width = suggestions
        .iter()
        .map(|c| c.name.len() + 1)
        .max()
        .unwrap_or(0);
    // A window that follows the selection, so dozens of skills fit.
    let first = app
        .suggestion
        .saturating_sub(MAX_SUGGESTIONS - 1)
        .min(suggestions.len().saturating_sub(MAX_SUGGESTIONS));
    let mut lines: Vec<L> = suggestions
        .iter()
        .enumerate()
        .skip(first)
        .take(MAX_SUGGESTIONS)
        .map(|(i, c)| {
            let active = i == app.suggestion;
            let caret = if active {
                format!("{} ", theme::PROMPT)
            } else {
                "  ".into()
            };
            Line::from(vec![
                pad(INDENT),
                Span::styled(
                    format!("{caret}{:<w$}", format!("/{}", c.name), w = name_width + 2),
                    if active {
                        theme::accent()
                    } else {
                        theme::dim()
                    },
                ),
                // One line each: skill descriptions run long.
                Span::styled(
                    ellipsize(
                        c.description,
                        width.saturating_sub(INDENT + name_width + 4).max(8),
                    ),
                    if active {
                        theme::strong()
                    } else {
                        theme::dim()
                    },
                ),
            ])
        })
        .collect();
    lines.push(Line::from(vec![
        pad(INDENT),
        Span::styled(" ↑↓ select · tab complete · enter run", theme::faint()),
    ]));
    lines.push(Line::default());
    lines
}

fn status_line(app: &App) -> L {
    let mut fields = vec![
        format!("{}/{}", app.provider.as_str(), app.model),
        format!("cwd {}", app.cwd),
    ];
    if !app.allowed_rules.is_empty() {
        fields.push(format!("always: {}", app.allowed_rules.join(", ")));
    }
    if app.verbose {
        fields.push("tool output shown".into());
    }
    if app.scroll > 0 {
        fields.push(format!("scrolled up {} lines · pgdn to return", app.scroll));
    }
    Line::styled(fields.join(" · "), theme::dim())
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let width = paper_width(area.width) as usize;
    let page = Rect {
        x: area.x + theme::MARGIN.min(area.width / 10),
        width: (width as u16).min(area.width),
        ..area
    };

    // Bottom panel: whatever is waiting on the user, then the status bar.
    let mut bottom: Vec<L> = Vec::new();
    let mut cursor = None;
    if let Some(since) = app.busy_since.filter(|_| app.pending.is_empty()) {
        bottom.push(thinking_line(since));
    }
    if let Some(error) = &app.view.error {
        bottom.push(Line::from(vec![
            pad(INDENT),
            Span::styled(format!("{} {error}", theme::TOOL_FAILED), theme::error()),
        ]));
    }
    if let Some(entry) = &app.key_entry {
        bottom.extend(key_entry_lines(entry));
    } else if let Some(picker) = &app.picker {
        bottom.extend(picker_lines(picker));
    } else if let Some(pending) = app.pending.front() {
        bottom.extend(permission_lines(pending, width));
    } else if !app.busy() {
        bottom.extend(suggestion_lines(app, width));
        let (lines, (row, col)) = composer_lines(app, width);
        cursor = Some((bottom.len() + row, col));
        bottom.extend(lines);
    }
    bottom.push(rule(width));
    bottom.push(status_line(app));
    let bottom: Vec<L> = bottom
        .into_iter()
        .flat_map(|l| hard_wrap(l, width))
        .collect();

    let bottom_height = (bottom.len() as u16).min(page.height.saturating_sub(1));
    let [top, bottom_area] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(bottom_height)]).areas(page);

    // Transcript: header first, one blank line between entries.
    let mut transcript = header_lines(
        width,
        (area.height as usize).saturating_sub(10),
        &format!("{}/{}", app.provider.as_str(), app.model),
        &app.cwd,
    );
    for entry in &app.view.entries {
        transcript.push(Line::default());
        transcript.extend(entry_lines(entry, width, app.verbose));
    }
    let transcript: Vec<L> = transcript
        .into_iter()
        .flat_map(|l| hard_wrap(l, width))
        .collect();
    let height = top.height as usize;
    let max_scroll = transcript.len().saturating_sub(height);
    app.scroll = app.scroll.min(max_scroll);
    let end = transcript.len() - app.scroll;
    let start = end.saturating_sub(height);
    // Short transcripts sit at the top, right under the header.
    frame.render_widget(Paragraph::new(transcript[start..end].to_vec()), top);
    frame.render_widget(Paragraph::new(bottom), bottom_area);

    if let Some((row, col)) = cursor
        && (row as u16) < bottom_area.height
    {
        frame.set_cursor_position(Position::new(
            bottom_area.x + (col as u16).min(bottom_area.width.saturating_sub(1)),
            bottom_area.y + row as u16,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderName;

    fn text(lines: &[L]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn key_entry_draws_only_the_length_of_the_key() {
        let entry = KeyEntry {
            provider: ProviderName::Glm,
            value: "sk-secret".into(),
            error: Some("bad".into()),
        };
        let out = text(&key_entry_lines(&entry)).join("\n");
        assert!(
            out.contains("•••••••••") && !out.contains("secret"),
            "{out}"
        );
        assert!(out.contains("Enter API key — ") && out.contains("bad"));
    }

    #[test]
    fn markdown_renders_headings_lists_quotes_and_rules() {
        let out = text(&markdown_lines(
            "# Title\n- one\n  - two\n1. first\n> quoted\n---",
            40,
        ));
        assert_eq!(out[1], "━━ Title");
        assert_eq!(out[3], "• one");
        assert_eq!(out[4], "  • two");
        assert_eq!(out[5], "1. first");
        assert_eq!(out[6], "    quoted");
        assert_eq!(out[8], "─".repeat(40));
    }

    #[test]
    fn markdown_code_fences_drop_the_language_and_survive_an_open_fence() {
        let out = text(&markdown_lines(
            "before\n```rust\nlet x = 1;\n```\nafter",
            30,
        ));
        assert_eq!(
            out,
            vec![
                "before",
                "",
                &"─".repeat(30),
                "  let x = 1;",
                &"─".repeat(30),
                "",
                "after"
            ]
        );
        let open = text(&markdown_lines("```\nfn a()", 30));
        assert_eq!(
            open[open.len() - 2],
            "  fn a()",
            "streaming open fence renders as code"
        );
    }

    #[test]
    fn inline_bold_and_code_become_styled_spans() {
        let spans = inline_spans("use **this** and `that`");
        let contents: Vec<&str> = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(contents, vec!["use ", "this", " and ", "`that`"]);
        assert_eq!(spans[1].style, theme::strong());
    }

    #[test]
    fn list_continuations_align_under_the_text() {
        let long = format!("- {}", "word ".repeat(12));
        let out = text(&markdown_lines(&long, 30));
        assert!(out[0].starts_with("• "));
        assert!(out[1].starts_with("  w"), "{:?}", out[1]);
    }

    #[test]
    fn hard_wrap_splits_styled_spans_by_display_width() {
        let line = Line::from(vec![Span::raw("ab"), Span::styled("cdéf", theme::strong())]);
        let rows = hard_wrap(line, 3);
        assert_eq!(text(&rows), vec!["abc", "déf"]);
        assert_eq!(text(&hard_wrap(Line::raw("世界!"), 4)), vec!["世界", "!"]);
    }

    #[test]
    fn tool_lines_show_call_and_result_on_the_rail() {
        let tool = ToolView {
            call_id: "c".into(),
            tool_name: "read_file".into(),
            status: ToolStatus::Done,
            detail: "src/a.ts · first line".into(),
            output: Some("first line\nsecond".into()),
        };
        assert_eq!(
            text(&tool_lines(&tool, 60, false)),
            vec!["  ⏺ read_file(src/a.ts)", "    ⎿ first line"]
        );
        assert_eq!(
            tool_lines(&tool, 60, true).len(),
            4,
            "verbose adds the output"
        );
    }

    #[test]
    fn header_rows_line_up_with_the_border() {
        let lines = header_lines(60, 20, "openai/gpt-4o-mini", "/tmp");
        for line in &lines {
            assert_eq!(line.width(), 60, "{line:?}");
        }
        assert_eq!(
            header_lines(60, 3, "m", "c").len(),
            5,
            "height caps at max_rows"
        );
    }

    #[test]
    fn hr_detection() {
        assert!(is_hr("---"));
        assert!(is_hr(" * * * "));
        assert!(!is_hr("--"));
        assert!(!is_hr("-*-"));
    }
}
