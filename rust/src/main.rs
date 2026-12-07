//! my-agent: a hand-rolled terminal coding agent (Rust port, Phase 1:
//! providers, tools, agent loop and a line-based REPL).

mod agent;
mod config;
mod permissions;
mod providers;
mod runtime;

use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};
use tokio::sync::Mutex;

use agent::ChatMessage;
use permissions::{
    AskUserGate, Asker, AutoApproveGate, PermissionGate, PermissionRequest, PermissionResponse,
};
use runtime::{AgentEvent, MAX_TURNS, RunStatus, Runtime};

/// Constraints that must survive every trim, so they live in the context.
const PERMISSION_CONSTRAINTS: &str = "## Permissions
- Mutating Tool Calls (writes, edits, shell commands) require approval before they run.
- A denied Tool Call comes back to you as an error. Do not retry it unchanged — propose an alternative.
- Never ask for secrets, API keys or tokens, and never write them to files or memory.";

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

type SharedLines = Arc<Mutex<Lines<BufReader<Stdin>>>>;

/// Asks on the terminal, sharing stdin with the REPL (which is idle while a
/// run is waiting on the gate).
struct StdinAsker(SharedLines);

#[async_trait]
impl Asker for StdinAsker {
    async fn ask(&self, request: &PermissionRequest) -> Option<PermissionResponse> {
        let always = request
            .rule_key
            .as_deref()
            .map_or(String::new(), |k| format!(" / [a]lways for {k}"));
        loop {
            eprint!(
                "\n? [{}] Allow {}? [y]es once{always} / [n]o: ",
                request.tool_name, request.summary
            );
            let line = self.0.lock().await.next_line().await.ok()??;
            match line.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return Some(PermissionResponse::Once),
                "a" | "always" if request.rule_key.is_some() => {
                    return Some(PermissionResponse::Always);
                }
                "n" | "no" | "" => return Some(PermissionResponse::Deny),
                _ => continue,
            }
        }
    }
}

fn print_event(event: AgentEvent) {
    match event {
        AgentEvent::TextDelta(delta) => {
            print!("{delta}");
            let _ = std::io::stdout().flush();
        }
        AgentEvent::AssistantMessage(m) if !m.content.is_empty() && !m.content.ends_with('\n') => {
            println!()
        }
        AgentEvent::ToolStart {
            tool_name,
            args_json,
            ..
        } => eprintln!("⏺ {tool_name} {args_json}"),
        AgentEvent::ToolResult { output, .. } => {
            let mut lines = output.lines();
            let first = lines.next().unwrap_or("");
            let more = lines.count();
            let suffix = if more > 0 {
                format!(" (+{more} lines)")
            } else {
                String::new()
            };
            eprintln!("  ⎿ {first}{suffix}");
        }
        AgentEvent::ToolDenied { reason, .. } => eprintln!("  ⎿ denied: {reason}"),
        AgentEvent::Error(error) => eprintln!("✗ {error}"),
        _ => {}
    }
}

async fn repl(flags: config::CliFlags, cfg: config::AgentConfig) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let debug = flags.debug;
    let mut provider = providers::create_provider(&cfg);
    let registry = agent::tools::default_registry();
    let lines: SharedLines = Arc::new(Mutex::new(BufReader::new(tokio::io::stdin()).lines()));
    let gate: Box<dyn PermissionGate> = if flags.yolo {
        Box::new(AutoApproveGate)
    } else {
        Box::new(AskUserGate::new(StdinAsker(lines.clone())))
    };

    let mut history = vec![
        ChatMessage::system(build_system_prompt(&cwd, &top_level_listing(&cwd))),
        ChatMessage::system(PERMISSION_CONSTRAINTS),
    ];

    eprintln!(
        "my-agent · {} · {} · {}",
        provider.name(),
        provider.model(),
        cwd.display()
    );
    eprintln!(
        "Type a request. /effort <level> sets reasoning effort, /exit quits. Ctrl-C cancels a running turn.\n"
    );

    loop {
        eprint!("> ");
        let line = tokio::select! {
            line = async { lines.lock().await.next_line().await } => line?,
            _ = tokio::signal::ctrl_c() => None,
        };
        let Some(line) = line else { break };
        let input = line.trim();
        match input {
            "" => continue,
            "/exit" | "/quit" => break,
            _ => {}
        }
        if let Some(level) = input.strip_prefix("/effort") {
            match level.trim().parse::<providers::ReasoningEffort>() {
                // Providers whose model has no reasoning controls ignore it.
                Ok(effort) => {
                    provider.set_reasoning_effort(effort);
                    eprintln!("effort set to {effort} for {}\n", provider.model());
                }
                Err(e) => eprintln!("{e}\n"),
            }
            continue;
        }

        let before = history.len();
        history.push(ChatMessage::user(input));
        let runtime = Runtime {
            provider: provider.as_ref(),
            registry: &registry,
            gate: gate.as_ref(),
            cwd: cwd.clone(),
            max_turns: MAX_TURNS,
        };
        let mut on_event = |event: AgentEvent| {
            if debug {
                eprintln!("[debug] {event:?}");
            }
            print_event(event);
        };
        let outcome = tokio::select! {
            outcome = runtime.run(&mut history, &mut on_event) => Some(outcome),
            _ = tokio::signal::ctrl_c() => None,
        };
        match outcome {
            Some(o) if o.status == RunStatus::Failed => {
                if debug {
                    eprintln!(
                        "[debug] failed after {} turn(s): {}",
                        o.turns,
                        o.error.unwrap_or_default()
                    );
                }
                // A failed turn may end on unanswered tool calls; drop it so the
                // next request is valid for every provider.
                history.truncate(before);
            }
            Some(o) => {
                if debug {
                    eprintln!("[debug] completed in {} turn(s)", o.turns);
                }
            }
            None => {
                eprintln!("\n✗ cancelled");
                history.truncate(before);
            }
        }
        eprintln!();
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    let flags = match config::parse_args(std::env::args().skip(1)) {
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
    for (set, flag) in [
        (flags.session_id.is_some(), "--session"),
        (flags.continue_last, "--continue"),
        (flags.security_mode.is_some(), "--security-mode"),
    ] {
        if set {
            eprintln!("warning: {flag} is not supported by the Rust port yet; ignoring it");
        }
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
    match runtime.block_on(repl(flags, cfg)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
