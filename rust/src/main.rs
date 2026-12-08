//! my-agent: a hand-rolled terminal coding agent (Rust port).

mod agent;
mod config;
mod context;
mod credentials;

// shortcut: only examples/opentui-demo.rs uses OpenTUI so far; drop this once tui/ is ported to it.
#[cfg(feature = "opentui")]
use opentui as _;
mod eval;
mod mcp;
mod memory;
mod observability;
mod permissions;
mod providers;
mod repl;
mod runtime;
mod security;
mod session;
mod skills;
mod subagent;
mod tui;

use std::io::IsTerminal as _;
use std::path::Path;

use agent::ChatMessage;

/// Constraints that must survive every trim, so they live in the context.
const PERMISSION_CONSTRAINTS: &str = "## Permissions
- Mutating Tool Calls (writes, edits, shell commands) require approval before they run.
- A denied Tool Call comes back to you as an error. Do not retry it unchanged — propose an alternative.
- Never ask for secrets, API keys or tokens, and never write them to files or memory.";

/// The messages every conversation starts with.
pub fn initial_history(cwd: &Path, skills: &skills::SkillRegistry) -> Vec<ChatMessage> {
    let mut prompt = build_system_prompt(cwd, &top_level_listing(cwd));
    if let Some(catalog) = skills.catalog() {
        prompt = format!("{prompt}\n\n{catalog}");
    }
    vec![
        ChatMessage::system(prompt),
        ChatMessage::system(PERMISSION_CONSTRAINTS),
    ]
}

fn build_system_prompt(cwd: &Path, top_level: &str) -> String {
    [
        "You are my-agent, a terminal coding agent working in the user's project directory.",
        "You can read, create, edit, search files and run shell commands via your tools.",
        "Use tools when they help with the user's request; prefer relative paths; be concise and direct.",
        "Only call a tool when the user actually asks for an action. For a greeting, thanks, or small talk, reply in one short sentence without calling any tools.",
        "Never repeat, restate, or echo back the user's message. Answer their request directly without greeting or preamble.",
        "",
        &format!("Project root: {}", cwd.display()),
        &format!("Top-level entries:\n{top_level}"),
    ]
    .join("\n")
}

/// Up to 40 non-hidden top-level entries, directories marked with `/`.
fn top_level_listing(cwd: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(cwd) else {
        return "(unavailable)".into();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            Some(if is_dir { format!("{name}/") } else { name })
        })
        .collect();
    names.sort();
    names.truncate(40);
    if names.is_empty() {
        "(empty directory)".into()
    } else {
        names.join("\n")
    }
}

fn main() -> std::process::ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // `my-agent eval …` is a sibling entry point with its own flags.
    if argv.first().is_some_and(|a| a == "eval") {
        // SAFETY: no other thread exists yet; the tokio runtime starts below.
        unsafe { config::load_dotenv(Path::new(".")) };
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        return std::process::ExitCode::from(runtime.block_on(eval::run(&argv[1..])));
    }
    let flags = match config::parse_args(argv) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            return std::process::ExitCode::from(2);
        }
    };
    if flags.help {
        print!("{}", config::USAGE);
        return std::process::ExitCode::SUCCESS;
    }
    // SAFETY: no other thread exists yet; the tokio runtime starts below.
    unsafe { config::load_dotenv(Path::new(".")) };
    let cfg = match config::load_config(&flags) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    // The TUI needs a real terminal on both ends; pipes get the line REPL.
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if !interactive && cfg.api_key.is_empty() {
        eprintln!(
            "Missing API key for {}. Export {} or run my-agent in a terminal and use /provider.",
            cfg.provider.as_str(),
            cfg.provider.api_key_env()
        );
        return std::process::ExitCode::FAILURE;
    }
    let result = if interactive {
        runtime.block_on(tui::run(flags, cfg))
    } else {
        runtime.block_on(repl::run(flags, cfg))
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
