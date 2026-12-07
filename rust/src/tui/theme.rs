//! Terminal-native theme: hierarchy from weight and brightness, one accent hue.
//! Red is reserved for errors, green for success, amber for warnings.

use ratatui::style::{Color, Modifier, Style};

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub const BRAND: Color = rgb(0xcd694a);
pub const GRAY: Color = rgb(0x949494);
pub const FAINT: Color = rgb(0x565f89);
pub const OK: Color = rgb(0x4ea96f);
pub const ERROR: Color = rgb(0xf7768e);
pub const WARN: Color = rgb(0xe0af68);
pub const PLAN: Color = rgb(0x5fafaf);
/// Identifiers in a tool call: paths, commands, model ids.
pub const ARG: Color = rgb(0x7dcfff);

/// Bold terminal foreground: user input, headings, emphasis.
pub fn strong() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}
/// Default terminal foreground.
pub fn body() -> Style {
    Style::new()
}
/// Readable secondary: labels, metadata, details.
pub fn dim() -> Style {
    Style::new().fg(Color::Gray)
}
/// Tertiary hints only; never for content the user must read.
pub fn faint() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}
/// The single accent: agent identity, active selection, frames.
pub fn accent() -> Style {
    Style::new().fg(BRAND)
}
pub fn arg() -> Style {
    Style::new().fg(ARG)
}
/// Structural glyphs (⎿ rails, parens). Not readable content.
pub fn rail() -> Style {
    Style::new().fg(FAINT)
}
pub fn ok() -> Style {
    Style::new().fg(OK)
}
pub fn warn() -> Style {
    Style::new().fg(WARN)
}
pub fn error() -> Style {
    Style::new().fg(ERROR).add_modifier(Modifier::BOLD)
}

pub const PROMPT: &str = "❯";
pub const TOOL_CALL: &str = "⏺";
pub const TOOL_RESULT: &str = "⎿";
pub const TOOL_FAILED: &str = "✗";
pub const NOTICE: &str = "·";
pub const BULLET: &str = "•";

/// Slowly drifting glyph, so a long wait reads as "working", not "stuck".
pub const THINK_FRAMES: [&str; 10] = ["·", "✢", "✳", "✶", "✻", "✽", "✻", "✶", "✳", "✢"];
pub const THINK_VERBS: [&str; 6] = [
    "Thinking",
    "Percolating",
    "Noodling",
    "Conjuring",
    "Herding",
    "Rummaging",
];

/// Columns of gutter left and right of the page.
pub const MARGIN: u16 = 3;
/// Lines of set text never get wider than this.
pub const MAX_WIDTH: u16 = 84;
/// Indent under a role label.
pub const INDENT: usize = 2;

/// Usable page width for a terminal `columns` wide: margins respected,
/// capped so lines breathe.
pub fn paper_width(columns: u16) -> u16 {
    let cols = if columns >= 20 { columns } else { 80 };
    cols.saturating_sub(MARGIN * 2).clamp(20, MAX_WIDTH)
}

/// Word-wrap to `width` chars: long words hard-break, blank lines survive
/// as paragraph space, runs of whitespace collapse.
pub fn wrap_paper(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        if raw.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in raw.split_whitespace() {
            let candidate_len = if current.is_empty() {
                word.chars().count()
            } else {
                current.chars().count() + 1 + word.chars().count()
            };
            if candidate_len > width && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                current.push_str(word);
            } else {
                if !current.is_empty() {
                    current.push(' ');
                }
                current.push_str(word);
            }
            while current.chars().count() > width {
                let split = current
                    .char_indices()
                    .nth(width)
                    .map_or(current.len(), |(i, _)| i);
                lines.push(current[..split].to_string());
                current = current[split..].to_string();
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_at_the_width_boundary_on_spaces() {
        assert_eq!(
            wrap_paper("one two three four five", 8),
            vec!["one two", "three", "four", "five"]
        );
        assert_eq!(wrap_paper("aa bb cc dd", 5), vec!["aa bb", "cc dd"]);
    }

    #[test]
    fn hard_breaks_words_longer_than_the_width() {
        assert_eq!(wrap_paper("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn keeps_blank_lines_and_normalizes_spaces() {
        assert_eq!(wrap_paper("a\n\nb", 10), vec!["a", "", "b"]);
        assert_eq!(wrap_paper("hello   world", 40), vec!["hello world"]);
    }

    #[test]
    fn paper_width_floors_degenerate_columns_and_caps() {
        assert_eq!(paper_width(0), 74);
        assert_eq!(paper_width(200), 84);
        assert!(paper_width(30) >= 20);
    }
}
