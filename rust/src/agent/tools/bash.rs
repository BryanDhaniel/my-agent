use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent::registry::{Tool, ToolContext, non_empty, parse_input};
use crate::agent::truncate_chars;
use crate::security::ResourceLimit;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 120_000;
const MAX_OUTPUT_CHARS: usize = 10_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BashInput {
    command: String,
    timeout_ms: Option<u64>,
}

fn bash_input(args: &Value) -> Result<BashInput, String> {
    let input: BashInput = parse_input(args)?;
    non_empty("command", &input.command)?;
    if let Some(ms) = input.timeout_ms
        && (ms == 0 || ms > MAX_TIMEOUT_MS)
    {
        return Err(format!("timeoutMs: must be between 1 and {MAX_TIMEOUT_MS}"));
    }
    Ok(input)
}

fn section(label: &str, text: &str, max: usize) -> Option<String> {
    let text = text.trim_end();
    if text.trim().is_empty() {
        return None;
    }
    Some(match truncate_chars(text, max) {
        Some(cut) => format!("{label}:\n{cut}\n[{label} truncated at {max} chars]"),
        None => format!("{label}:\n{text}"),
    })
}

pub struct RunBash;

#[async_trait]
impl Tool for RunBash {
    fn name(&self) -> &'static str {
        "run_bash"
    }
    fn description(&self) -> &'static str {
        "Run a shell command in the project directory and see its output. Use for builds, tests, git status, listing files, etc."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "minLength": 1, "description": "The shell command to run"},
                "timeoutMs": {
                    "type": "integer",
                    "exclusiveMinimum": 0,
                    "maximum": MAX_TIMEOUT_MS,
                    "description": format!("Timeout in ms (default {DEFAULT_TIMEOUT_MS}, max {MAX_TIMEOUT_MS})")
                }
            },
            "required": ["command"]
        })
    }
    fn mutating(&self) -> bool {
        true
    }
    fn validate(&self, args: &Value) -> Result<(), String> {
        bash_input(args).map(|_| ())
    }
    /// Allowlist identity: the program being invoked (first command token).
    fn rule_key(&self, args: &Value) -> Option<String> {
        let input = bash_input(args).ok()?;
        Some(
            input
                .command
                .split_whitespace()
                .next()
                .unwrap_or(&input.command)
                .to_string(),
        )
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> anyhow::Result<String> {
        let input = bash_input(&args).map_err(anyhow::Error::msg)?;
        let requested = input.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        let limit = ctx
            .security
            .resource_limit(ResourceLimit::CommandDurationMs);
        let timeout = Duration::from_millis(limit.map_or(requested, |l| requested.min(l)));

        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&input.command)
            .current_dir(&ctx.cwd)
            // Never the agent's own environment: API keys stay out of reach.
            .env_clear()
            .envs(ctx.security.safe_env())
            .env("NO_COLOR", "1")
            // The child must never read the terminal the agent is using.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        let Ok(result) = tokio::time::timeout(timeout, child.wait_with_output()).await else {
            // shortcut: output produced before the timeout is lost; stream it if that matters.
            return Ok(format!(
                "exit code: signal\nstderr:\n[timed out after {}ms]",
                timeout.as_millis()
            ));
        };
        let output = result?;
        let code = output
            .status
            .code()
            .map_or_else(|| "signal".to_string(), |c| c.to_string());

        let mut parts = vec![format!("exit code: {code}")];
        let max = ctx
            .security
            .resource_limit(ResourceLimit::OutputBytes)
            .map_or(MAX_OUTPUT_CHARS, |l| l as usize);
        parts.extend(section(
            "stdout",
            &String::from_utf8_lossy(&output.stdout),
            max,
        ));
        parts.extend(section(
            "stderr",
            &String::from_utf8_lossy(&output.stderr),
            max,
        ));
        Ok(parts.join("\n"))
    }
}
