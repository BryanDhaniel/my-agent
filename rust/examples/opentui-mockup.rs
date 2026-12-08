//! Screen-only mockup of a desktop-style layout for the TUI, drawn with
//! OpenTUI. Nothing talks to the agent; every message is canned.
//!
//! Run with `cargo run --example opentui-mockup --features opentui`.
//! Ctrl+B or the « / » buttons close and open the sessions sidebar, Ctrl+D the diff panel, Enter sends
//! the composer text as a fake user message, clicking a tool card collapses
//! or expands it, Ctrl+C quits.

use opentui::prelude::*;

/// Warm dark palette for the mockup (original colors, not any product's).
fn theme() -> Theme {
    Theme {
        background: Color::hex(0x1c1b19),
        surface: Color::hex(0x262522),
        foreground: Color::hex(0xe8e4dc),
        muted: Color::hex(0x8c877d),
        accent: Color::hex(0xe0915f),
        border: Color::hex(0x3a3833),
        focus: Color::hex(0xe0915f),
        highlight_bg: Color::hex(0x33312d),
        highlight_fg: Color::hex(0xf2eee6),
        input_bg: Color::hex(0x262522),
        input_focused_bg: Color::hex(0x2b2a26),
        success: Color::hex(0x8fbf7f),
        warning: Color::hex(0xe0c060),
        error: Color::hex(0xe07a6a),
        ..Theme::dark()
    }
}

/// (group, title, last active); the first is the open session.
const SESSIONS: [(&str, &str, &str); 6] = [
    ("Today", "Fix clamp off-by-one", "now"),
    ("Today", "Port evals to Rust", "2h"),
    ("Today", "Live model picker", "5h"),
    ("Earlier", "MCP stdio client", "Tue"),
    ("Earlier", "Observability logs", "Mon"),
    ("Earlier", "Sub-agent runs", "Dec 1"),
];

/// Sidebar labels recede to this grey; the open session alone is full ink.
const SIDEBAR_LABEL: Color = Color::hex(0xb3ada2);

const PATCH: &str = "--- a/src/mathx.mjs
+++ b/src/mathx.mjs
@@ -1,4 +1,8 @@
 export function add(a, b) { return a + b; }
 export function subtract(a, b) { return a - b; }
+
+export function clamp(value, min, max) {
+  return Math.min(Math.max(value, min), max);
+}
";

/// One sidebar row: optional icon, label, and a grey note on the right
/// (a time or a shortcut). The active row is marked by brightness and a
/// one-step lighter fill, never by colour; every row takes that fill on hover.
fn nav_row(app: &App, icon: &str, label: &str, note: &str, active: bool) -> View {
    let t = app.theme();
    let rest = if active { t.highlight_bg } else { t.background };
    let row = View::new(app)
        .row()
        .margin_x(1)
        .padding_x(1)
        .bg(rest)
        .mouse_pointer(MousePointer::POINTER);
    if !icon.is_empty() {
        row.add(&Text::new(app, format!("{icon}  ")).fg(t.muted).shrink(0.0));
    }
    row.add(
        &Text::new(app, label)
            .fg(if active {
                t.highlight_fg
            } else {
                SIDEBAR_LABEL
            })
            .wrap(WrapMode::None)
            .truncate(true)
            .grow(1.0),
    );
    row.add(&Text::new(app, format!(" {note}")).fg(t.muted).shrink(0.0));
    row.on_hover({
        let row = row.clone();
        move |_cx, hovered| {
            row.bg(if hovered { t.highlight_bg } else { rest });
        }
    });
    row
}

// Icons stay ASCII or Latin-1 so every monospace font draws them one column wide, the same size.
fn icon_button(app: &App, icon: &str) -> Text {
    let t = app.theme();
    let button = Text::new(app, format!(" {icon} "))
        .fg(t.muted)
        .mouse_pointer(MousePointer::POINTER);
    button.on_hover({
        let button = button.clone();
        move |_cx, hovered| {
            button.fg(if hovered { t.highlight_fg } else { t.muted });
        }
    });
    button
}

/// The open sidebar and the slim rail that replaces it when closed. Exactly
/// one of the two is visible.
pub struct Sidebar {
    pub open: View,
    pub rail: View,
}

impl Sidebar {
    fn toggle(open: &View, rail: &View) {
        let show = !open.is_visible();
        open.visible(show);
        rail.visible(!show);
    }
}

/// The local account name, from the environment; the mockup invents no user.
fn user_name() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "you".into())
}

/// Bottom of the sidebar: an initial as the avatar, the user's name, and
/// the account the agent runs on. `compact` is the rail's avatar alone.
fn profile(app: &App, compact: bool) -> View {
    let t = app.theme();
    let name = user_name();
    let initial: String = name
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default();
    // A filled square spanning the name's two lines (one line on the rail).
    let avatar = View::new(app)
        .size(if compact { 3 } else { 4 }, if compact { 1 } else { 2 })
        .bg(Color::hex(0x4a4640))
        .justify(Justify::Start)
        .align_items(Align::Center)
        .shrink(0.0)
        .child(&Text::new(app, initial).fg(t.highlight_fg).bold());
    let row = View::new(app)
        .row()
        .gap(1)
        .margin_x(if compact { 0 } else { 1 })
        .padding_x(1)
        .padding_y(if compact { 0 } else { 1 })
        .mouse_pointer(MousePointer::POINTER)
        .child(&avatar);
    if !compact {
        row.add(
            &View::new(app)
                .grow(1.0)
                .child(
                    &Text::new(app, name)
                        .fg(t.highlight_fg)
                        .wrap(WrapMode::None)
                        .truncate(true),
                )
                .child(
                    &Text::new(app, "OpenAI · API key")
                        .fg(t.muted)
                        .wrap(WrapMode::None)
                        .truncate(true),
                ),
        );
        row.add(&Text::new(app, "^").fg(t.muted).shrink(0.0));
    }
    row.on_hover({
        let row = row.clone();
        move |_cx, hovered| {
            row.bg(if hovered {
                t.highlight_bg
            } else {
                t.background
            });
        }
    });
    row
}

/// Both sidebar states share the canvas ground and one quiet rule on the right.
fn sidebar_frame(app: &App, width: u32) -> View {
    let t = app.theme();
    View::new(app)
        .width(width)
        .bg(t.background)
        .border(BorderStyle::Single)
        .border_sides(Sides::RIGHT)
        .border_color(t.border)
        .padding_y(1)
}

fn sidebar(app: &App) -> Sidebar {
    let t = app.theme();
    let close = icon_button(app, "«");
    // Product, then the scope it works in.
    let identity = View::new(app)
        .padding_edge(Edge::Left, 2)
        .child(
            &View::new(app)
                .row()
                .child(
                    &Text::new(app, "my-agent")
                        .fg(t.highlight_fg)
                        .bold()
                        .grow(1.0),
                )
                .child(&close),
        )
        .child(
            &Text::new(app, "mathx · ~/projects/mathx")
                .fg(t.muted)
                .wrap(WrapMode::None)
                .truncate(true),
        );

    let actions = View::new(app)
        .margin_edge(Edge::Top, 1)
        .child(&nav_row(app, "+", "New session", "^N", false))
        .child(&nav_row(app, "/", "Search", "^K", false));

    let sessions = View::new(app);
    let mut group = "";
    for (i, (name, title, when)) in SESSIONS.iter().enumerate() {
        if *name != group {
            group = name;
            sessions.add(
                &Text::new(app, *name)
                    .fg(t.muted)
                    .padding_edge(Edge::Left, 2)
                    .margin_edge(Edge::Top, 1),
            );
        }
        sessions.add(&nav_row(app, "", title, when, i == 0));
    }

    let footer = profile(app, false);

    let open = sidebar_frame(app, 32)
        .child(&identity)
        .child(&actions)
        .child(&sessions)
        .child(&View::new(app).grow(1.0))
        .child(&footer);

    let expand = icon_button(app, "»");
    let rail = sidebar_frame(app, 5)
        .gap(1)
        .child(&Text::new(app, " m").fg(t.highlight_fg).bold())
        .child(&expand)
        .child(&icon_button(app, "+"))
        .child(&icon_button(app, "/"))
        .child(&View::new(app).grow(1.0))
        .child(&profile(app, true))
        .visible(false);

    for button in [&close, &expand] {
        button.on_click({
            let (open, rail) = (open.clone(), rail.clone());
            move |_cx, _event| Sidebar::toggle(&open, &rail)
        });
    }
    Sidebar { open, rail }
}

fn user_message(app: &App, text: &str) -> View {
    let t = app.theme();
    View::new(app)
        .bg(t.highlight_bg)
        .padding_x(2)
        .padding_y(1)
        .child(&Text::new(app, text).fg(t.highlight_fg))
}

fn assistant_message(app: &App, markdown: &str) -> View {
    View::new(app)
        .padding_x(2)
        .child(&Markdown::new(app).set_markdown(markdown))
}

/// A tool call: one header line (status, name, target) and a body that a
/// click on the header shows or hides.
fn tool_card(app: &App, name: &str, target: &str, status: &str, body: &str, open: bool) -> View {
    let t = app.theme();
    let color = if status == "✓" {
        t.success
    } else {
        t.warning
    };
    let chevron = Text::new(app, if open { "▾ " } else { "▸ " }).fg(t.muted);
    let header = View::new(app)
        .row()
        .mouse_pointer(MousePointer::POINTER)
        .child(&chevron)
        .child(&Text::new(
            app,
            vec![
                status.fg(color),
                " ".into(),
                name.bold(),
                "  ".into(),
                target.fg(t.muted),
            ],
        ));
    let content = View::new(app)
        .padding_edge(Edge::Left, 2)
        .child(&Text::new(app, body).fg(t.muted))
        .visible(open);
    header.on_click({
        let content = content.clone();
        move |_cx, _event| {
            let show = !content.is_visible();
            content.visible(show);
            chevron.set_text(if show { "▾ " } else { "▸ " });
        }
    });
    View::new(app)
        .margin_x(2)
        .border(BorderStyle::Rounded)
        .border_color(t.border)
        .padding_x(1)
        .child(&header)
        .child(&content)
}

fn chip(app: &App, label: &str, value: &str) -> Text {
    let t = app.theme();
    Text::new(
        app,
        vec![
            format!(" {label} ").fg(t.muted),
            format!("{value} ").fg(t.foreground),
        ],
    )
    .bg(t.highlight_bg)
    .wrap(WrapMode::None)
    .shrink(0.0)
    .mouse_pointer(MousePointer::POINTER)
}

fn diff_panel(app: &App) -> View {
    let t = app.theme();
    let diff = Diff::new(app)
        .filetype("javascript")
        .view(DiffView::Unified)
        .grow(1.0);
    diff.set_diff(PATCH);
    View::new(app)
        .width(54)
        .border(BorderStyle::Single)
        .border_sides(Sides::LEFT)
        .border_color(t.border)
        .padding_x(1)
        .gap(1)
        .child(&Text::new(
            app,
            vec!["Changes ".bold(), "src/mathx.mjs  +4 −0".fg(t.muted)],
        ))
        .child(&diff)
}

/// Handles the test needs.
pub struct Mockup {
    pub sidebar: Sidebar,
    pub diff: View,
    pub composer: Textarea,
}

fn build(app: &App) -> Mockup {
    let t = app.theme();
    let transcript = ScrollBox::new(app).sticky(true).grow(1.0);
    transcript
        .add(&user_message(app, "clamp() is missing from src/mathx.mjs and the test fails. Fix it."))
        .add(&assistant_message(app, "I'll look at the module and its test first."))
        .add(&tool_card(app, "Read", "src/mathx.mjs", "✓", "export function add(a, b) …\nexport function subtract(a, b) …", false))
        .add(&tool_card(app, "Edit", "src/mathx.mjs", "✓", "+ export function clamp(value, min, max) {\n+   return Math.min(Math.max(value, min), max);\n+ }", true))
        .add(&tool_card(app, "Bash", "node --test", "✓", "# tests 3\n# pass 3\n# fail 0", false))
        .add(&assistant_message(
            app,
            "Added `clamp(value, min, max)`; it bounds `value` to the inclusive range. **All 3 tests pass.**",
        ));

    // Enter sends, Alt+Enter starts a new line (the reverse of Textarea's default).
    let composer = Textarea::new(app)
        .placeholder("Ask anything, / for commands, @ for files")
        .bind("return", EditorAction::Submit)
        .bind("alt+return", EditorAction::Newline)
        .height(2);
    composer.on_submit({
        let (app, transcript) = (app.clone(), transcript.clone());
        let composer = composer.clone();
        move |_cx, text| {
            if !text.trim().is_empty() {
                transcript.add(&user_message(&app, text.trim()));
                transcript.scroll_to_bottom();
            }
            composer.set_text("");
        }
    });
    let composer_box = View::new(app)
        .margin_x(2)
        .border(BorderStyle::Rounded)
        .border_color(t.border)
        .highlight_focus()
        .padding_x(1)
        .child(&composer)
        .child(
            &View::new(app)
                .row()
                .gap(1)
                .child(&chip(app, "model", "gpt-4o-mini"))
                .child(&chip(app, "effort", "medium"))
                .child(&chip(app, "mode", "ask"))
                .child(&Text::new(app, "").grow(1.0))
                .child(
                    &Text::new(app, "⏎ send  ⌃B sessions  ⌃D changes")
                        .fg(t.muted)
                        .wrap(WrapMode::None)
                        .truncate(true),
                ),
        );

    let header = View::new(app)
        .row()
        .padding_x(2)
        .child(&Text::new(app, "Fix clamp off-by-one").bold().grow(1.0))
        .child(&Text::new(app, "~/projects/mathx · 6.1k tokens").fg(t.muted));
    let main = View::new(app)
        .grow(1.0)
        .gap(1)
        .padding_y(1)
        .child(&header)
        .child(&transcript)
        .child(&composer_box);
    let sidebar = sidebar(app);
    let diff = diff_panel(app).visible(false);
    app.root()
        .row()
        .bg(t.background)
        .child(&sidebar.open)
        .child(&sidebar.rail)
        .child(&main)
        .child(&diff);
    composer.focus();
    // Captured before the composer, which binds Ctrl+D itself.
    app.on_key_capture({
        let (open, rail, diff) = (sidebar.open.clone(), sidebar.rail.clone(), diff.clone());
        move |cx, key| {
            if key.matches("ctrl+b") {
                Sidebar::toggle(&open, &rail);
            } else if key.matches("ctrl+d") {
                diff.visible(!diff.is_visible());
            } else {
                return;
            }
            cx.stop_propagation();
        }
    });
    Mockup {
        sidebar,
        diff,
        composer,
    }
}

fn main() -> opentui::Result<()> {
    let app = App::new(AppOptions::default().with_theme(theme()))?;
    build(&app);
    app.run()
}

#[cfg(test)]
mod tests {
    use opentui::prelude::*;
    use opentui::testing::TestApp;

    fn screen(app: &TestApp, rows: u32) -> String {
        let frame = app.render();
        (0..rows)
            .map(|y| frame.row(y).trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn lays_out_sidebar_transcript_composer_and_toggles_panels() {
        let app = TestApp::new(140, 40);
        let ui = super::build(&app);
        let text = screen(&app, 40);
        for want in [
            "New session",
            "Port evals to Rust",
            "clamp() is missing",
            "node --test",
            "model gpt-4o-mini",
        ] {
            assert!(text.contains(want), "missing {want:?}:\n{text}");
        }
        assert!(!text.contains("Changes"), "diff panel starts hidden");

        app.press("ctrl+d");
        app.press("ctrl+b");
        assert!(
            ui.diff.is_visible() && !ui.sidebar.open.is_visible() && ui.sidebar.rail.is_visible()
        );
        let text = screen(&app, 40);
        assert!(
            text.contains("Changes") && !text.contains("Port evals to Rust"),
            "{text}"
        );

        app.type_text("hello there");
        app.press("return");
        let text = screen(&app, 40);
        assert!(text.contains("hello there"), "{text}");
        assert_eq!(ui.composer.text(), "", "cleared after sending");
        assert!(ui.composer.is_focused());
    }

    #[test]
    fn sidebar_buttons_close_and_reopen_it() {
        let app = TestApp::new(140, 40);
        let ui = super::build(&app);
        let text = screen(&app, 40);
        assert!(
            text.contains("Today") && text.contains("Earlier") && text.contains("New session"),
            "{text}"
        );
        let first = text.lines().nth(1).unwrap();
        // Column, not byte offset: the row holds multi-byte glyphs.
        let close = first
            .chars()
            .position(|c| c == '«')
            .expect("close button on the header row");
        app.click(close as u16, 1);
        assert!(!ui.sidebar.open.is_visible() && ui.sidebar.rail.is_visible());
        let text = screen(&app, 40);
        assert!(!text.contains("Port evals") && text.contains('»'), "{text}");
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains('»'))
            .unwrap();
        let x = line.chars().position(|c| c == '»').unwrap();
        app.click(x as u16, y as u16);
        assert!(ui.sidebar.open.is_visible() && !ui.sidebar.rail.is_visible());
    }
}
