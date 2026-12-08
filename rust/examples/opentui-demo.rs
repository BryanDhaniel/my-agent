//! OpenTUI smoke demo: the agent's header and an input box, drawn by
//! OpenTUI's native renderer. Run with
//! `cargo run --example opentui-demo --features opentui` (q or Ctrl+C quits).

use opentui::prelude::*;

/// Header card and a focused prompt input, as the real TUI will lay them out.
fn build(app: &App) -> Input {
    let theme = app.theme();
    let header = View::new(app)
        .border(BorderStyle::Rounded)
        .border_color(theme.accent)
        .title(" my-agent ")
        .padding_x(1)
        .child(&Text::new(
            app,
            vec!["openai/".into(), "gpt-4o-mini".fg(theme.accent).bold()],
        ));
    let input = Input::new(app).placeholder("Ask anything…");
    let prompt = View::new(app)
        .border(BorderStyle::Rounded)
        .padding_x(1)
        .child(&input);
    app.root().gap(1).child(&header).child(&prompt);
    input.focus();
    input
}

fn main() -> opentui::Result<()> {
    let app = App::new(AppOptions::default())?;
    build(&app);
    app.on_key(|cx, key| {
        if key.matches("q") {
            cx.quit();
        }
    });
    app.run()
}

#[cfg(test)]
mod tests {
    use opentui::testing::TestApp;

    #[test]
    fn renders_header_and_takes_input() {
        let app = TestApp::new(40, 8);
        let input = super::build(&app);
        app.type_text("hi");
        assert_eq!(input.value(), "hi");
        let frame = app.render();
        let text: Vec<String> = (0..8)
            .map(|y| frame.row(y).trim_end().to_string())
            .collect();
        assert!(text[0].contains("my-agent"), "{text:#?}");
        assert!(text[1].contains("openai/gpt-4o-mini"), "{text:#?}");
        assert!(text.iter().any(|row| row.contains("hi")), "{text:#?}");
    }
}
