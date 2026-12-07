//! Observability: structured events and counters for every run, sub-agent
//! and tool call. Events go to a JSON-lines log under
//! `~/.my-agent/logs/` (a terminal sink would draw over the TUI); counters
//! back `/stats`. Nothing here can fail a run: every write is best effort,
//! and every value is redacted before it is written.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::memory::{iso_now, new_id};
use crate::runtime::AgentEvent;
use crate::security::secrets::redact_secrets;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    fn of(event: &str) -> Self {
        match event {
            e if e.ends_with(".failed") => Self::Error,
            "permission.denied" | "security.denied" | "task.skipped" => Self::Warn,
            "notice" | "llm.request.started" => Self::Debug,
            _ => Self::Info,
        }
    }
}

/// Keys whose values never reach the log, whatever they contain. Token
/// counts (`inputTokens`) are not tokens.
static FORBIDDEN_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(api_?key|^key$|token$|secret|password|passwd|authorization|credential|cookie|bearer)")
        .unwrap()
});

/// Counters shown by `/stats`.
pub mod metric {
    pub const RUNS: &str = "agent_runs_total";
    pub const RUNS_FAILED: &str = "agent_runs_failed";
    pub const LLM_REQUESTS: &str = "llm_requests_total";
    pub const LLM_FAILED: &str = "llm_requests_failed";
    pub const INPUT_TOKENS: &str = "llm_input_tokens";
    pub const OUTPUT_TOKENS: &str = "llm_output_tokens";
    pub const TOOL_CALLS: &str = "tool_calls_total";
    pub const TOOL_FAILED: &str = "tool_calls_failed";
    pub const TOOL_DENIED: &str = "tool_calls_denied";
    pub const SECURITY_DENIALS: &str = "security_denials_total";
    pub const SUBAGENTS: &str = "subagent_runs_total";
    pub const SUBAGENTS_FAILED: &str = "subagent_runs_failed";
}

#[derive(Default)]
struct State {
    counters: BTreeMap<&'static str, u64>,
    /// Start times of in-flight LLM requests and tool calls.
    started: HashMap<String, Instant>,
}

pub struct Observability {
    pub run_id: String,
    level: Level,
    /// Where events are written, if anywhere.
    pub log_file: Option<PathBuf>,
    out: Mutex<Option<std::fs::File>>,
    state: Mutex<State>,
}

impl Default for Observability {
    /// Counters only, no log: for tests and anything without a home.
    fn default() -> Self {
        Self::new(None, Level::Info)
    }
}

impl Observability {
    fn new(file: Option<PathBuf>, level: Level) -> Self {
        let out = file.as_ref().and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(path)
                .ok()
        });
        Self {
            run_id: format!("run_{}", new_id()),
            level,
            log_file: out.as_ref().and(file),
            out: Mutex::new(out),
            state: Mutex::new(State::default()),
        }
    }

    /// Log to `~/.my-agent/logs/<date>.jsonl`; `debug` adds per-step detail.
    pub fn to_log_dir(debug: bool) -> Self {
        let dir = std::env::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".my-agent/logs");
        let made = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir);
        let file = made
            .ok()
            .map(|_| dir.join(format!("{}.jsonl", &iso_now()[..10])));
        Self::new(file, if debug { Level::Debug } else { Level::Info })
    }

    pub fn emit(&self, event: &str, execution: &str, fields: Value) {
        let level = Level::of(event);
        if level < self.level {
            return;
        }
        let mut out = self.out.lock().unwrap();
        let Some(file) = out.as_mut() else { return };
        let mut record = Map::new();
        record.insert("timestamp".into(), iso_now().into());
        record.insert("level".into(), level.as_str().into());
        record.insert("event".into(), event.into());
        record.insert("runId".into(), self.run_id.clone().into());
        record.insert("executionId".into(), execution.into());
        if let Value::Object(fields) = fields {
            record.extend(sanitize(fields));
        }
        let _ = writeln!(file, "{}", Value::Object(record));
    }

    pub fn count(&self, name: &'static str, by: u64) {
        *self.state.lock().unwrap().counters.entry(name).or_default() += by;
    }

    pub fn counter(&self, name: &str) -> u64 {
        self.state
            .lock()
            .unwrap()
            .counters
            .get(name)
            .copied()
            .unwrap_or(0)
    }

    fn start(&self, key: String) {
        self.state
            .lock()
            .unwrap()
            .started
            .insert(key, Instant::now());
    }

    fn elapsed_ms(&self, key: &str) -> Option<u64> {
        let started = self.state.lock().unwrap().started.remove(key)?;
        Some(started.elapsed().as_millis() as u64)
    }

    /// Turn one agent event into log lines and counters.
    pub fn observe(&self, execution: &str, event: &AgentEvent) {
        let llm_key = format!("llm:{execution}");
        match event {
            AgentEvent::LlmRequested { turn } => {
                self.count(metric::LLM_REQUESTS, 1);
                self.start(llm_key);
                self.emit("llm.request.started", execution, json!({ "turn": turn }));
            }
            AgentEvent::LlmCompleted { turn, usage } => {
                let (input, output) = usage
                    .as_ref()
                    .map_or((None, None), |u| (u.input_tokens, u.output_tokens));
                self.count(metric::INPUT_TOKENS, input.unwrap_or(0));
                self.count(metric::OUTPUT_TOKENS, output.unwrap_or(0));
                self.emit(
                    "llm.request.completed",
                    execution,
                    json!({ "turn": turn, "durationMs": self.elapsed_ms(&llm_key), "inputTokens": input, "outputTokens": output }),
                );
            }
            AgentEvent::Error(error) if self.elapsed_ms(&llm_key).is_some() => {
                self.count(metric::LLM_FAILED, 1);
                self.emit("llm.request.failed", execution, json!({ "error": error }));
            }
            AgentEvent::ToolStart {
                call_id, tool_name, ..
            } => {
                self.count(metric::TOOL_CALLS, 1);
                self.start(format!("tool:{call_id}"));
                self.emit("tool.started", execution, json!({ "toolName": tool_name }));
            }
            AgentEvent::ToolResult {
                call_id, tool_name, ..
            } => {
                // Absent when the call was denied or failed, already logged.
                if let Some(ms) = self.elapsed_ms(&format!("tool:{call_id}")) {
                    self.emit(
                        "tool.completed",
                        execution,
                        json!({ "toolName": tool_name, "durationMs": ms }),
                    );
                }
            }
            AgentEvent::ToolFailed {
                call_id,
                tool_name,
                error,
            } => {
                self.count(metric::TOOL_FAILED, 1);
                self.elapsed_ms(&format!("tool:{call_id}"));
                self.emit(
                    "tool.failed",
                    execution,
                    json!({ "toolName": tool_name, "error": error }),
                );
            }
            AgentEvent::ToolDenied {
                call_id,
                tool_name,
                reason,
            } => {
                self.count(metric::TOOL_DENIED, 1);
                self.elapsed_ms(&format!("tool:{call_id}"));
                let event = if reason.starts_with("blocked by security policy") {
                    self.count(metric::SECURITY_DENIALS, 1);
                    "security.denied"
                } else {
                    "permission.denied"
                };
                self.emit(
                    event,
                    execution,
                    json!({ "toolName": tool_name, "reason": reason }),
                );
            }
            AgentEvent::Notice(text) => self.emit("notice", execution, json!({ "text": text })),
            _ => {}
        }
    }

    /// `/stats` rows: label and value.
    pub fn summary(&self) -> Vec<(String, String)> {
        let c = |name| self.counter(name);
        let mut rows = vec![
            (
                "runs".to_string(),
                format!("{} ({} failed)", c(metric::RUNS), c(metric::RUNS_FAILED)),
            ),
            (
                "llm requests".into(),
                format!(
                    "{} ({} failed)",
                    c(metric::LLM_REQUESTS),
                    c(metric::LLM_FAILED)
                ),
            ),
            (
                "tokens".into(),
                format!(
                    "{} in · {} out",
                    c(metric::INPUT_TOKENS),
                    c(metric::OUTPUT_TOKENS)
                ),
            ),
            (
                "tool calls".into(),
                format!(
                    "{} ({} failed, {} denied, {} by security policy)",
                    c(metric::TOOL_CALLS),
                    c(metric::TOOL_FAILED),
                    c(metric::TOOL_DENIED),
                    c(metric::SECURITY_DENIALS)
                ),
            ),
            (
                "sub-agents".into(),
                format!(
                    "{} ({} failed)",
                    c(metric::SUBAGENTS),
                    c(metric::SUBAGENTS_FAILED)
                ),
            ),
        ];
        rows.push((
            "log".into(),
            self.log_file
                .as_ref()
                .map_or_else(|| "off".to_string(), |p| p.display().to_string()),
        ));
        rows
    }
}

/// Drop forbidden keys; redact every string. Unknown shapes are flattened
/// to text first so a secret cannot hide inside them.
fn sanitize(fields: Map<String, Value>) -> Map<String, Value> {
    fields
        .into_iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| {
            let v = match v {
                _ if FORBIDDEN_KEY.is_match(&k) => "[redacted]".into(),
                Value::String(s) => redact_secrets(&s).into(),
                Value::Number(_) | Value::Bool(_) => v,
                other => redact_secrets(&other.to_string()).into(),
            };
            (k, v)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::TokenUsage;

    fn lines(path: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn redacts_values_and_drops_sensitive_keys() {
        let fields = json!({
            "apiKey": "anything",
            "error": "auth failed with sk-abcdefghijklmnopqrstuvwxyz123456",
            "args": { "token": "x" },
            "accessToken": "x",
            "inputTokens": 5,
            "turns": 3,
            "skip": null,
        });
        let Value::Object(fields) = fields else {
            unreachable!()
        };
        let out = sanitize(fields);
        assert_eq!(out["apiKey"], "[redacted]");
        assert!(
            !out["error"].as_str().unwrap().contains("abcdefghij"),
            "{}",
            out["error"]
        );
        assert!(out["args"].is_string());
        assert_eq!(out["turns"], 3);
        assert_eq!(
            (out["accessToken"].as_str(), out["inputTokens"].as_u64()),
            (Some("[redacted]"), Some(5))
        );
        assert!(!out.contains_key("skip"));
    }

    #[test]
    fn logs_events_and_counts_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let obs = Observability::new(Some(path.clone()), Level::Info);
        let e = "exec_main";
        obs.observe(e, &AgentEvent::LlmRequested { turn: 0 });
        obs.observe(
            e,
            &AgentEvent::LlmCompleted {
                turn: 0,
                usage: Some(TokenUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(4),
                    ..Default::default()
                }),
            },
        );
        let start = |id: &str| AgentEvent::ToolStart {
            call_id: id.into(),
            tool_name: "run_bash".into(),
            args_json: "{}".into(),
        };
        obs.observe(e, &start("c1"));
        obs.observe(
            e,
            &AgentEvent::ToolResult {
                call_id: "c1".into(),
                tool_name: "run_bash".into(),
                output: "ok".into(),
            },
        );
        obs.observe(e, &start("c2"));
        obs.observe(
            e,
            &AgentEvent::ToolDenied {
                call_id: "c2".into(),
                tool_name: "run_bash".into(),
                reason: "blocked by security policy: nope".into(),
            },
        );
        obs.observe(e, &AgentEvent::Notice("debug only".into()));

        let events: Vec<String> = lines(&path)
            .iter()
            .map(|l| l["event"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            events,
            vec![
                "llm.request.completed",
                "tool.started",
                "tool.completed",
                "tool.started",
                "security.denied"
            ],
            "debug-level events are filtered at info"
        );
        let first = &lines(&path)[0];
        assert_eq!(
            (first["inputTokens"].as_u64(), first["executionId"].as_str()),
            (Some(10), Some(e))
        );
        assert!(first["runId"].as_str().unwrap().starts_with("run_"));
        assert_eq!(lines(&path)[4]["level"], "warn");

        assert_eq!(obs.counter(metric::TOOL_CALLS), 2);
        assert_eq!(obs.counter(metric::SECURITY_DENIALS), 1);
        let summary = obs.summary();
        assert_eq!(summary[2], ("tokens".into(), "10 in · 4 out".into()));
        assert_eq!(summary[5].1, path.display().to_string());
        assert_eq!(Observability::default().summary()[5].1, "off");
    }
}
