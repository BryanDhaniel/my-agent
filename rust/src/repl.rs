//! Line-based front end, used when stdin is not a terminal (pipes, scripts).

use std::io::Write as _;
use std::sync::Arc;

use crate::session::{self, SessionStore};

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};
use tokio::sync::Mutex;

use crate::config::{AgentConfig, CliFlags};
use crate::permissions::{
    AskUserGate, Asker, AutoApproveGate, PermissionGate, PermissionRequest, PermissionResponse,
};
use crate::providers::ReasoningEffort;
use crate::runtime::{AgentEvent, RunStatus, Runtime};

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
        AgentEvent::Notice(text) => eprintln!("  · {text}"),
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

pub async fn run(flags: CliFlags, cfg: AgentConfig) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let debug = flags.debug;
    let lines: SharedLines = Arc::new(Mutex::new(BufReader::new(tokio::io::stdin()).lines()));
    let gate: Arc<dyn PermissionGate> = if flags.yolo {
        Arc::new(AutoApproveGate)
    } else {
        Arc::new(AskUserGate::new(StdinAsker(lines.clone())))
    };
    let (log, resumed) = session::open(
        SessionStore::default(),
        flags.session_id.as_deref(),
        flags.continue_last,
    )
    .map_err(anyhow::Error::msg)?;
    let id = log.id().to_string();
    let (messages, summary) = resumed.map_or((Vec::new(), None), |s| (s.messages, s.summary));
    let mut runtime = Runtime::new(&cfg, gate, cwd.clone(), log, summary);
    runtime.obs = Arc::new(crate::observability::Observability::to_log_dir(debug));
    for line in runtime.attach_mcp().await {
        eprintln!("{line}");
    }
    for warning in &runtime.skills.warnings {
        eprintln!("warning: {warning}");
    }
    let mut history = crate::initial_history(&cwd, &runtime.skills);
    if !messages.is_empty() {
        eprintln!("resumed session {id}, {} messages", messages.len());
    }
    history.extend(messages);

    eprintln!(
        "my-agent · {} · {} · {}",
        runtime.provider.name(),
        runtime.provider.model(),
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
            match level.trim().parse::<ReasoningEffort>() {
                // Providers whose model has no reasoning controls ignore it.
                Ok(effort) => {
                    runtime.reasoning_effort = Some(effort);
                    eprintln!("effort set to {effort} for {}\n", runtime.provider.model());
                }
                Err(e) => eprintln!("{e}\n"),
            }
            continue;
        }

        let before = history.len();
        history.push(crate::agent::ChatMessage::user(input));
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
