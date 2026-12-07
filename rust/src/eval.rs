//! `my-agent eval`: run curated tasks through the real agent and grade them
//! with each task's own validation command.
//!
//! A task is `evals/tasks/<id>/task.json` plus a fixture directory. Each run
//! copies the fixture to a temporary directory, lets the agent work there
//! with every tool call approved (the sandbox is the temp copy and the
//! workspace security policy), then runs the validation command. Runs are
//! stored as JSON in `~/.my-agent/evaluations/` in the same shape the
//! TypeScript app writes, so either app can list and compare them.

use std::collections::BTreeMap;
use std::io::{BufRead as _, IsTerminal as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{AgentConfig, ProviderName};
use crate::credentials::Credentials;
use crate::memory::{iso_now, new_id};
use crate::permissions::AutoApproveGate;
use crate::runtime::{AgentEvent, RunStatus, Runtime};
use crate::security::SecurityMode;
use crate::session::{SessionLog, SessionStore};

pub const CATEGORIES: [&str; 5] = ["bug-fix", "feature", "refactor", "testing", "debugging"];
const DEFAULT_MAX_TURNS: usize = 25;
const DEFAULT_VALIDATION_TIMEOUT_MS: u64 = 60_000;

/// stdout writes that ignore a closed pipe (`my-agent eval --results | head`)
/// instead of panicking like `println!`.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}
macro_rules! out_raw {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = write!(std::io::stdout(), $($arg)*);
    }};
}

const HELP: &str = "my-agent eval — run curated tasks through the real agent

Usage:
  my-agent eval [options]

Options:
  --provider <name>      Provider to run (openai|anthropic|gemini|glm).
  --model <id>           Model id (defaults to the provider default).
  --compare <p...>       Run the same task set across several providers and
                         print a side-by-side comparison.
  --tasks <id,id>        Run only these task ids (default: all discovered).
  --tasks-dir <path>     Task dataset directory (default: ./evals/tasks).
  --results-dir <path>   Where runs are stored (default: ~/.my-agent/evaluations).
  --dry-run              Plan the run; make NO API calls.
  --results              List previously stored runs (no API calls).
  --compare-runs <a> <b> Compare two stored runs (no API calls).
  --list-tasks           List available task ids (no API calls).
  --pricing <default|file.json>  Enable estimated cost (default: \"unknown\").
  --max-turns <n>        Per-task turn cap (default: the task's, else 25).
  --json                 Emit JSON instead of a formatted report.
  --yes                  Skip the cost-safety confirmation for real runs.
  --help                 Show this help.
";

#[derive(Debug, Default, PartialEq)]
pub struct Args {
    provider: Option<String>,
    model: Option<String>,
    compare: Vec<String>,
    tasks: Vec<String>,
    tasks_dir: Option<PathBuf>,
    results_dir: Option<PathBuf>,
    dry_run: bool,
    results: bool,
    compare_runs: Option<(String, String)>,
    list_tasks: bool,
    pricing: Option<String>,
    max_turns: Option<usize>,
    json: bool,
    yes: bool,
    help: bool,
}

pub fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut args = Args::default();
    let mut i = 0;
    while i < argv.len() {
        let flag = argv[i].as_str();
        let mut next = || {
            i += 1;
            argv.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--help" | "-h" => args.help = true,
            "--provider" => args.provider = Some(next()?),
            "--model" => args.model = Some(next()?),
            "--tasks-dir" => args.tasks_dir = Some(next()?.into()),
            "--results-dir" => args.results_dir = Some(next()?.into()),
            "--pricing" => args.pricing = Some(next()?),
            "--max-turns" => {
                let value = next()?;
                args.max_turns = Some(value.parse().ok().filter(|n| *n > 0).ok_or(format!(
                    "--max-turns expects a positive number (got \"{value}\")"
                ))?);
            }
            "--tasks" => {
                args.tasks = next()?
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
            }
            "--compare" => {
                while argv.get(i + 1).is_some_and(|a| !a.starts_with("--")) {
                    i += 1;
                    args.compare.push(argv[i].clone());
                }
            }
            "--compare-runs" => args.compare_runs = Some((next()?, next()?)),
            "--dry-run" => args.dry_run = true,
            "--results" => args.results = true,
            "--list-tasks" => args.list_tasks = true,
            "--json" => args.json = true,
            "--yes" => args.yes = true,
            other => return Err(format!("Unknown eval flag: {other}")),
        }
        i += 1;
    }
    Ok(args)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: String,
    pub category: String,
    pub prompt: String,
    pub fixture: String,
    pub max_turns: Option<usize>,
    pub command: String,
    pub validation_cwd: Option<String>,
    pub timeout_ms: Option<u64>,
}

/// Task ids: directories holding a `task.json`, sorted.
pub fn list_tasks(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().join("task.json").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    ids.sort();
    ids
}

pub fn load_task(id: &str, dir: &Path) -> Result<Task, String> {
    let file = dir.join(id).join("task.json");
    let raw = std::fs::read_to_string(&file)
        .map_err(|_| format!("Task not found: {id} (missing {})", file.display()))?;
    let v: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Task {id}: task.json is not valid JSON — {e}"))?;
    let fail = |m: String| Err(format!("Invalid task: {}: {m}", file.display()));
    if !v.is_object() {
        return fail("expected a JSON object".into());
    }
    if let Some(declared) = v.get("id").filter(|d| d.as_str() != Some(id)) {
        return fail(format!(
            "\"id\" ({declared}) must match the directory name \"{id}\""
        ));
    }
    let text = |key: &str| {
        v[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    if text("prompt").is_none() {
        return fail("\"prompt\" is required and must be a non-empty string".into());
    }
    let Some(category) = text("category").filter(|c| CATEGORIES.contains(&c.as_str())) else {
        return fail(format!(
            "\"category\" must be one of {} (got {})",
            CATEGORIES.join(", "),
            v["category"]
        ));
    };
    let validation = &v["validation"];
    let Some(command) = validation["command"]
        .as_str()
        .filter(|c| !c.trim().is_empty())
    else {
        return fail("\"validation.command\" is required and must be a non-empty string".into());
    };
    for (value, what, ok) in [
        (
            &validation["cwd"],
            "validation.cwd",
            validation["cwd"].is_string(),
        ),
        (
            &validation["timeoutMs"],
            "validation.timeoutMs",
            validation["timeoutMs"].is_u64(),
        ),
        (&v["fixture"], "fixture", v["fixture"].is_string()),
        (&v["maxTurns"], "maxTurns", v["maxTurns"].is_u64()),
    ] {
        if !value.is_null() && !ok {
            return fail(format!("\"{what}\" has the wrong type"));
        }
    }
    Ok(Task {
        id: id.into(),
        category,
        prompt: v["prompt"].as_str().unwrap_or_default().to_string(),
        fixture: v["fixture"].as_str().unwrap_or("fixture").into(),
        max_turns: v["maxTurns"].as_u64().map(|n| n as usize),
        command: command.into(),
        validation_cwd: validation["cwd"].as_str().map(String::from),
        timeout_ms: validation["timeoutMs"].as_u64(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Price {
    pub input_per_m_tok: f64,
    pub output_per_m_tok: f64,
}

/// USD per million tokens; a model matches its exact id, else the longest
/// listed prefix.
const BUILTIN_PRICING: [(&str, f64, f64); 10] = [
    ("gpt-4o", 2.5, 10.0),
    ("gpt-4o-mini", 0.15, 0.6),
    ("gpt-4.1", 2.0, 8.0),
    ("gpt-4.1-mini", 0.4, 1.6),
    ("claude-sonnet-4-5", 3.0, 15.0),
    ("claude-3-5-haiku", 0.8, 4.0),
    ("gemini-2.5-flash", 0.3, 2.5),
    ("gemini-3.5-flash-lite", 0.1, 0.4),
    ("gemini-3.8-flash", 0.3, 2.5),
    ("glm-4.6", 0.5, 0.5),
];

pub type Pricing = BTreeMap<String, Price>;

fn load_pricing(spec: Option<&str>) -> Result<Pricing, String> {
    match spec {
        None => Ok(Pricing::new()),
        Some("default") => Ok(BUILTIN_PRICING
            .iter()
            .map(|(m, i, o)| {
                (
                    m.to_string(),
                    Price {
                        input_per_m_tok: *i,
                        output_per_m_tok: *o,
                    },
                )
            })
            .collect()),
        Some(path) if Path::new(path).is_file() => {
            let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
            serde_json::from_str(&raw).map_err(|e| format!("--pricing {path}: {e}"))
        }
        Some(other) => Err(format!(
            "--pricing expects \"default\" or a JSON file path (got \"{other}\")"
        )),
    }
}

fn price_for(pricing: &Pricing, model: &str) -> Option<Price> {
    pricing.get(model).copied().or_else(|| {
        pricing
            .iter()
            .filter(|(key, _)| model.starts_with(key.as_str()))
            .max_by_key(|(key, _)| key.len())
            .map(|(_, p)| *p)
    })
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cost {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cost: Option<f64>,
    pub currency: String,
}

fn cost_of(tokens: &Tokens, price: Option<Price>) -> Cost {
    match price {
        None => Cost {
            total_cost: None,
            currency: "unknown".into(),
        },
        Some(p) => Cost {
            total_cost: Some(
                tokens.input_tokens.unwrap_or(0) as f64 / 1e6 * p.input_per_m_tok
                    + tokens.output_tokens.unwrap_or(0) as f64 / 1e6 * p.output_per_m_tok,
            ),
            currency: "USD".into(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskResult {
    pub id: String,
    pub category: String,
    pub prompt: String,
    /// passed | failed | error | timeout | skipped
    pub status: String,
    pub success: bool,
    pub provider: String,
    pub model: String,
    pub duration_ms: u64,
    pub llm_turns: usize,
    pub tool_calls: usize,
    pub tokens: Tokens,
    pub cost: Cost,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation_exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Summary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub success_rate: f64,
    pub avg_duration_ms: f64,
    pub avg_llm_turns: f64,
    pub avg_tool_calls: f64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_tokens: u64,
    pub cost_currency: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cost: Option<f64>,
}

pub fn summarize(results: &[&TaskResult]) -> Summary {
    let n = results.len();
    let avg = |f: &dyn Fn(&TaskResult) -> f64| {
        if n == 0 {
            0.0
        } else {
            results.iter().map(|r| f(r)).sum::<f64>() / n as f64
        }
    };
    let sum =
        |f: &dyn Fn(&Tokens) -> Option<u64>| results.iter().filter_map(|r| f(&r.tokens)).sum();
    let passed = results.iter().filter(|r| r.success).count();
    let costs: Vec<f64> = results.iter().filter_map(|r| r.cost.total_cost).collect();
    Summary {
        total: n,
        passed,
        failed: n - passed,
        success_rate: if n == 0 {
            0.0
        } else {
            passed as f64 / n as f64
        },
        avg_duration_ms: avg(&|r| r.duration_ms as f64),
        avg_llm_turns: avg(&|r| r.llm_turns as f64),
        avg_tool_calls: avg(&|r| r.tool_calls as f64),
        total_input_tokens: sum(&|t| t.input_tokens),
        total_output_tokens: sum(&|t| t.output_tokens),
        total_tokens: sum(&|t| t.total_tokens),
        cost_currency: results
            .first()
            .map_or("unknown".into(), |r| r.cost.currency.clone()),
        total_cost: (!costs.is_empty()).then(|| costs.iter().sum()),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvaluationRun {
    pub id: String,
    pub created_at: String,
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    pub dry_run: bool,
    pub tasks_dir: String,
    pub pricing_source: String,
    pub summary: Summary,
    #[serde(default)]
    pub category_breakdown: BTreeMap<String, Summary>,
    pub tasks: Vec<TaskResult>,
}

/// A fixture copy that removes itself.
struct Workdir(PathBuf);

impl Drop for Workdir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Exit code (or -1) and, on failure, why.
pub async fn validate(command: &str, cwd: &Path, timeout_ms: u64) -> (i32, Option<String>) {
    let child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env("CI", "true")
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(Duration::from_millis(timeout_ms), child).await {
        Err(_) => (
            -1,
            Some(format!("validation timed out after {timeout_ms}ms")),
        ),
        Ok(Err(e)) => (-1, Some(e.to_string())),
        Ok(Ok(out)) => {
            let code = out.status.code().unwrap_or(-1);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let tail: Vec<&str> = stderr.trim().lines().rev().take(3).collect();
            let error = (code != 0).then(|| {
                if tail.is_empty() {
                    format!("validation exited with code {code}")
                } else {
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                }
            });
            (code, error)
        }
    }
}

struct Runner {
    provider: ProviderName,
    model: String,
    api_key: String,
    tasks_dir: PathBuf,
    max_turns: Option<usize>,
    dry_run: bool,
    pricing: Pricing,
}

impl Runner {
    async fn run(&self, ids: &[String]) -> EvaluationRun {
        let mut results = Vec::new();
        for id in ids {
            eprintln!("eval · {id}");
            results.push(self.run_task(id).await);
        }
        let all: Vec<&TaskResult> = results.iter().collect();
        let category_breakdown = CATEGORIES
            .iter()
            .map(|c| {
                let subset: Vec<&TaskResult> =
                    results.iter().filter(|r| r.category == *c).collect();
                (c.to_string(), summarize(&subset))
            })
            .collect();
        EvaluationRun {
            id: format!("run_{}", new_id()),
            created_at: iso_now(),
            provider: self.provider.as_str().into(),
            model: self.model.clone(),
            commit_sha: commit_sha(),
            dry_run: self.dry_run,
            tasks_dir: self.tasks_dir.display().to_string(),
            pricing_source: if self.pricing.is_empty() {
                "unknown"
            } else {
                "configured"
            }
            .into(),
            summary: summarize(&all),
            category_breakdown,
            tasks: results,
        }
    }

    async fn run_task(&self, id: &str) -> TaskResult {
        let mut result = TaskResult {
            id: id.into(),
            category: "bug-fix".into(),
            prompt: String::new(),
            status: "error".into(),
            success: false,
            provider: self.provider.as_str().into(),
            model: self.model.clone(),
            duration_ms: 0,
            llm_turns: 0,
            tool_calls: 0,
            tokens: Tokens::default(),
            cost: Cost {
                total_cost: None,
                currency: "unknown".into(),
            },
            validation_exit_code: None,
            error: None,
            created_at: iso_now(),
        };
        let task = match load_task(id, &self.tasks_dir) {
            Ok(task) => task,
            Err(e) => {
                result.error = Some(e);
                return result;
            }
        };
        result.category = task.category.clone();
        result.prompt = task.prompt.clone();
        if self.dry_run {
            result.status = "skipped".into();
            return result;
        }

        let dir = Workdir(std::env::temp_dir().join(format!("my-agent-eval-{}", new_id())));
        let fixture = self.tasks_dir.join(id).join(&task.fixture);
        let prepared = if fixture.is_dir() {
            copy_dir(&fixture, &dir.0)
        } else {
            std::fs::create_dir_all(&dir.0)
        };
        if let Err(e) = prepared {
            result.error = Some(format!("could not prepare the fixture: {e}"));
            return result;
        }

        let cfg = AgentConfig {
            provider: self.provider,
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            security_mode: SecurityMode::Workspace,
        };
        let session = SessionLog::fresh(SessionStore::new(dir.0.join(".sessions")));
        let mut runtime = Runtime::new(
            &cfg,
            Arc::new(AutoApproveGate),
            dir.0.clone(),
            session,
            None,
        );
        runtime.max_turns = self
            .max_turns
            .or(task.max_turns)
            .unwrap_or(DEFAULT_MAX_TURNS);

        let started = Instant::now();
        let mut history = crate::initial_history(&dir.0, &runtime.skills);
        history.push(crate::agent::ChatMessage::user(task.prompt.clone()));
        let (mut turns, mut tools, mut tokens) = (0, 0, Tokens::default());
        let outcome = runtime
            .run(&mut history, &mut |event| match event {
                AgentEvent::LlmRequested { .. } => turns += 1,
                AgentEvent::ToolStart { .. } => tools += 1,
                AgentEvent::LlmCompleted { usage: Some(u), .. } => {
                    let add = |a: Option<u64>, b: Option<u64>| {
                        if a.is_none() && b.is_none() {
                            None
                        } else {
                            Some(a.unwrap_or(0) + b.unwrap_or(0))
                        }
                    };
                    tokens.input_tokens = add(tokens.input_tokens, u.input_tokens);
                    tokens.output_tokens = add(tokens.output_tokens, u.output_tokens);
                }
                _ => {}
            })
            .await;
        tokens.total_tokens = match (tokens.input_tokens, tokens.output_tokens) {
            (None, None) => None,
            (i, o) => Some(i.unwrap_or(0) + o.unwrap_or(0)),
        };

        result.status = match outcome.status {
            RunStatus::Completed => "passed".into(),
            RunStatus::Failed
                if outcome
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Turn limit")) =>
            {
                "timeout".into()
            }
            RunStatus::Failed => "failed".into(),
        };
        result.error = outcome.error;
        if result.status == "passed" {
            let cwd = task
                .validation_cwd
                .as_ref()
                .map_or(dir.0.clone(), |c| dir.0.join(c));
            let (code, error) = validate(
                &task.command,
                &cwd,
                task.timeout_ms.unwrap_or(DEFAULT_VALIDATION_TIMEOUT_MS),
            )
            .await;
            result.validation_exit_code = Some(code);
            if let Some(error) = error {
                result.status = "failed".into();
                result.error = Some(error);
            }
        }
        result.success = result.status == "passed";
        result.duration_ms = started.elapsed().as_millis() as u64;
        result.llm_turns = turns;
        result.tool_calls = tools;
        result.cost = cost_of(&tokens, price_for(&self.pricing, &self.model));
        result.tokens = tokens;
        result
    }
}

fn commit_sha() -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    fn save(&self, run: &EvaluationRun) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(&self.dir)?;
        let file = self.dir.join(format!("{}.json", run.id));
        std::fs::write(
            &file,
            serde_json::to_string_pretty(run).map_err(std::io::Error::other)?,
        )?;
        Ok(file)
    }

    fn load(&self, id: &str) -> Option<EvaluationRun> {
        serde_json::from_str(&std::fs::read_to_string(self.dir.join(format!("{id}.json"))).ok()?)
            .ok()
    }

    /// Readable runs, newest first.
    fn list(&self) -> Vec<EvaluationRun> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut runs: Vec<EvaluationRun> = entries
            .flatten()
            .filter_map(|e| self.load(e.file_name().to_str()?.strip_suffix(".json")?))
            .collect();
        runs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        runs
    }
}

fn pct(n: f64) -> String {
    format!("{:.0}%", n * 100.0)
}

fn signed(n: f64, digits: usize) -> String {
    format!("{}{n:.digits$}", if n >= 0.0 { "+" } else { "" })
}

pub fn format_run(run: &EvaluationRun) -> String {
    let s = &run.summary;
    let mut lines = vec![
        format!(
            "Evaluation run {}  ({}/{})",
            run.id, run.provider, run.model
        ),
        format!(
            "  {}{}  pricing: {}",
            if run.dry_run { "dry-run" } else { "executed" },
            run.commit_sha
                .as_ref()
                .map_or(String::new(), |c| format!(" @ {}", &c[..c.len().min(9)])),
            run.pricing_source
        ),
        format!(
            "  success rate: {}  ({}/{})",
            pct(s.success_rate),
            s.passed,
            s.total
        ),
        format!("  avg duration: {:.0} ms", s.avg_duration_ms),
        format!(
            "  avg LLM turns: {:.1}   avg tool calls: {:.1}",
            s.avg_llm_turns, s.avg_tool_calls
        ),
        format!(
            "  tokens: in {} / out {} / total {}",
            s.total_input_tokens, s.total_output_tokens, s.total_tokens
        ),
        format!(
            "  cost: {}",
            s.total_cost
                .map_or("unknown".into(), |c| format!("{c:.4} {}", s.cost_currency))
        ),
        String::new(),
        "Per task:".into(),
    ];
    for t in &run.tasks {
        lines.push(format!(
            "  {:<7} {:<22} [{}] {}ms turns:{} tools:{} tok:{}{}{}",
            t.status,
            t.id,
            t.category,
            t.duration_ms,
            t.llm_turns,
            t.tool_calls,
            t.tokens.total_tokens.unwrap_or(0),
            t.cost
                .total_cost
                .map_or(String::new(), |c| format!(" ~{c:.4}")),
            t.error
                .as_ref()
                .map_or(String::new(), |e| format!(" — {e}")),
        ));
    }
    lines.join("\n") + "\n"
}

pub fn format_table(runs: &[EvaluationRun]) -> String {
    let header = [
        "provider/model",
        "rate",
        "avg ms",
        "avg turns",
        "tok total",
        "cost",
    ]
    .map(String::from);
    let rows: Vec<[String; 6]> = runs
        .iter()
        .map(|r| {
            let s = &r.summary;
            [
                format!("{}/{}", r.provider, r.model),
                pct(s.success_rate),
                format!("{:.0}", s.avg_duration_ms),
                format!("{:.1}", s.avg_llm_turns),
                s.total_tokens.to_string(),
                s.total_cost
                    .map_or("unknown".into(), |c| format!("{c:.4} {}", s.cost_currency)),
            ]
        })
        .collect();
    let widths: Vec<usize> = (0..6)
        .map(|i| {
            rows.iter()
                .map(|r| r[i].len())
                .chain([header[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let fmt = |cells: &[String; 6]| {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c:<w$}", w = widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    let mut lines = vec!["Comparison:".to_string(), fmt(&header)];
    lines.extend(rows.iter().map(fmt));
    lines.join("\n") + "\n"
}

pub fn format_comparison(a: &EvaluationRun, b: &EvaluationRun) -> String {
    let (x, y) = (&a.summary, &b.summary);
    let mut lines = vec![
        format!("Comparison: {} → {}", a.id, b.id),
        format!(
            "  success rate: {} → {} (Δ {})",
            pct(x.success_rate),
            pct(y.success_rate),
            signed(y.success_rate - x.success_rate, 2)
        ),
        format!(
            "  avg duration:  {:.0} ms → {:.0} ms (Δ {} ms)",
            x.avg_duration_ms,
            y.avg_duration_ms,
            signed(y.avg_duration_ms - x.avg_duration_ms, 0)
        ),
        format!(
            "  total tokens:  {} → {} (Δ {})",
            x.total_tokens,
            y.total_tokens,
            signed(y.total_tokens as f64 - x.total_tokens as f64, 0)
        ),
    ];
    if let (Some(c1), Some(c2)) = (x.total_cost, y.total_cost) {
        lines.push(format!(
            "  total cost:    {c1:.4} → {c2:.4} (Δ {})",
            signed(c2 - c1, 4)
        ));
    }
    lines.join("\n") + "\n"
}

/// Real runs cost money: say so, then need --yes or a typed "y".
fn confirm_cost(provider: &str, model: &str, tasks: usize, dry_run: bool, yes: bool) -> bool {
    if dry_run {
        eprintln!("[dry-run] would run {tasks} task(s) on {provider}/{model} with no API calls.");
        return true;
    }
    eprintln!(
        "\n⚠️  Cost check: this will run {tasks} task(s) on {provider}/{model} and call the API.\n   Estimated cost is reported only if pricing is configured; otherwise it is \"unknown\"."
    );
    if yes {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        eprintln!("   Re-run with --yes to confirm, or use --dry-run to plan first.");
        return false;
    }
    eprint!("   Proceed? [y/N] ");
    let mut answer = String::new();
    let _ = std::io::stdin().lock().read_line(&mut answer);
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

fn print_json(value: &impl Serialize) {
    out!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_default()
    );
}

/// Entry point; returns the process exit code.
pub async fn run(argv: &[String]) -> u8 {
    let args = match parse_args(argv) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    if args.help {
        out_raw!("{HELP}");
        return 0;
    }
    let store = Store {
        dir: args.results_dir.clone().unwrap_or_else(|| {
            std::env::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".my-agent/evaluations")
        }),
    };
    let tasks_dir = match &args.tasks_dir {
        Some(dir) if dir.is_absolute() => dir.clone(),
        Some(dir) => std::env::current_dir().unwrap_or_default().join(dir),
        None => std::env::current_dir()
            .unwrap_or_default()
            .join("evals/tasks"),
    };

    if args.results {
        let runs = store.list();
        if args.json {
            let metas: Vec<Value> = runs
                .iter()
                .map(|r| serde_json::json!({ "id": r.id, "createdAt": r.created_at, "provider": r.provider, "model": r.model, "commitSha": r.commit_sha, "passed": r.summary.passed, "total": r.summary.total }))
                .collect();
            print_json(&metas);
        } else if runs.is_empty() {
            out!("No stored evaluation runs yet.");
        } else {
            out!("Stored evaluation runs (newest first):");
            for r in &runs {
                let sha = r
                    .commit_sha
                    .as_ref()
                    .map_or(String::new(), |c| format!(" @ {}", &c[..c.len().min(9)]));
                out!(
                    "  {}  {}/{}{sha}  {}/{} passed",
                    r.id,
                    r.provider,
                    r.model,
                    r.summary.passed,
                    r.summary.total
                );
            }
        }
        return 0;
    }
    if let Some((a, b)) = &args.compare_runs {
        let (Some(base), Some(cand)) = (store.load(a), store.load(b)) else {
            let missing = if store.load(a).is_none() { a } else { b };
            eprintln!("Run not found: {missing}");
            return 1;
        };
        if args.json {
            print_json(&serde_json::json!({ "baseline": base, "candidate": cand }));
        } else {
            out_raw!("{}", format_comparison(&base, &cand));
        }
        return 0;
    }
    if args.list_tasks {
        let ids = list_tasks(&tasks_dir);
        if ids.is_empty() {
            out!("No tasks found in {}", tasks_dir.display());
            return 0;
        }
        out!("Tasks in {}:", tasks_dir.display());
        for id in ids {
            match load_task(&id, &tasks_dir) {
                Ok(t) => out!(
                    "  {id}  [{}]  {}",
                    t.category,
                    t.prompt.lines().next().unwrap_or_default()
                ),
                Err(e) => out!("  {id}  (invalid: {e})"),
            }
        }
        return 0;
    }

    let pricing = match load_pricing(args.pricing.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let ids = if args.tasks.is_empty() {
        list_tasks(&tasks_dir)
    } else {
        args.tasks.clone()
    };
    let providers = if args.compare.is_empty() {
        vec![args.provider.clone().unwrap_or_else(|| "openai".into())]
    } else {
        args.compare.clone()
    };

    let mut runs = Vec::new();
    for name in &providers {
        let Some(provider) = ProviderName::parse(name) else {
            eprintln!("Unknown provider: {name}");
            return 2;
        };
        let model = args
            .model
            .clone()
            .unwrap_or_else(|| provider.default_model().into());
        let api_key = Credentials::default()
            .resolve(provider)
            .map(|(k, _)| k)
            .unwrap_or_default();
        if !args.dry_run && api_key.is_empty() {
            eprintln!(
                "Missing API key for {name}. Set {} or add one with /provider, or use --dry-run.",
                provider.api_key_env()
            );
            return 1;
        }
        if !confirm_cost(name, &model, ids.len(), args.dry_run, args.yes) {
            return 1;
        }
        let runner = Runner {
            provider,
            model,
            api_key,
            tasks_dir: tasks_dir.clone(),
            max_turns: args.max_turns,
            dry_run: args.dry_run,
            pricing: pricing.clone(),
        };
        let run = runner.run(&ids).await;
        match store.save(&run) {
            Ok(file) => eprintln!("saved {}", file.display()),
            Err(e) => eprintln!("could not save the run: {e}"),
        }
        runs.push(run);
    }

    if args.json {
        if runs.len() == 1 {
            print_json(&runs[0])
        } else {
            print_json(&runs)
        }
    } else if runs.len() == 1 {
        out_raw!("{}", format_run(&runs[0]));
    } else {
        out_raw!("{}", format_table(&runs));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(list: &[&str]) -> Vec<String> {
        list.iter().map(|x| x.to_string()).collect()
    }

    fn write_task(dir: &Path, id: &str, body: &str) {
        std::fs::create_dir_all(dir.join(id).join("fixture")).unwrap();
        std::fs::write(dir.join(id).join("task.json"), body).unwrap();
    }

    #[test]
    fn parses_flags() {
        let args = parse_args(&s(&[
            "--compare",
            "openai",
            "glm",
            "--tasks",
            "a, b,",
            "--max-turns",
            "5",
            "--dry-run",
            "--compare-runs",
            "x",
            "y",
        ]))
        .unwrap();
        assert_eq!(args.compare, s(&["openai", "glm"]));
        assert_eq!(args.tasks, s(&["a", "b"]));
        assert_eq!((args.max_turns, args.dry_run), (Some(5), true));
        assert_eq!(args.compare_runs, Some(("x".into(), "y".into())));
        assert_eq!(
            parse_args(&s(&["--nope"])).unwrap_err(),
            "Unknown eval flag: --nope"
        );
        assert!(parse_args(&s(&["--max-turns", "0"])).is_err());
        assert!(parse_args(&s(&["--model"])).is_err());
    }

    #[test]
    fn loads_and_validates_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        write_task(
            d,
            "ok",
            r#"{"category":"feature","prompt":"do it","maxTurns":3,"validation":{"command":"true","timeoutMs":100}}"#,
        );
        write_task(
            d,
            "bad-cat",
            r#"{"category":"chores","prompt":"p","validation":{"command":"true"}}"#,
        );
        write_task(
            d,
            "bad-id",
            r#"{"id":"other","category":"feature","prompt":"p","validation":{"command":"true"}}"#,
        );
        write_task(
            d,
            "no-cmd",
            r#"{"category":"feature","prompt":"p","validation":{}}"#,
        );
        std::fs::create_dir_all(d.join("not-a-task")).unwrap();

        assert_eq!(list_tasks(d), s(&["bad-cat", "bad-id", "no-cmd", "ok"]));
        let ok = load_task("ok", d).unwrap();
        assert_eq!(
            (ok.max_turns, ok.timeout_ms, ok.fixture.as_str()),
            (Some(3), Some(100), "fixture")
        );
        assert!(
            load_task("bad-cat", d)
                .unwrap_err()
                .contains("\"category\" must be one of")
        );
        assert!(
            load_task("bad-id", d)
                .unwrap_err()
                .contains("must match the directory name")
        );
        assert!(
            load_task("no-cmd", d)
                .unwrap_err()
                .contains("validation.command")
        );
        assert!(
            load_task("missing", d)
                .unwrap_err()
                .starts_with("Task not found: missing")
        );
    }

    #[test]
    fn the_repo_tasks_all_load() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../evals/tasks");
        let ids = list_tasks(&dir);
        assert!(ids.len() >= 10, "{ids:?}");
        for id in ids {
            load_task(&id, &dir).unwrap();
        }
    }

    #[tokio::test]
    async fn validation_reports_exit_code_stderr_and_timeouts() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(validate("exit 0", dir.path(), 5_000).await, (0, None));
        let (code, error) = validate("echo a >&2; echo b >&2; exit 3", dir.path(), 5_000).await;
        assert_eq!((code, error.as_deref()), (3, Some("a\nb")));
        assert_eq!(
            validate("test \"$CI\" = true", dir.path(), 5_000).await.0,
            0
        );
        assert_eq!(
            validate("sleep 5", dir.path(), 50).await,
            (-1, Some("validation timed out after 50ms".into()))
        );
    }

    #[tokio::test]
    async fn dry_run_and_load_errors_make_no_calls() {
        let dir = tempfile::tempdir().unwrap();
        write_task(
            dir.path(),
            "ok",
            r#"{"category":"testing","prompt":"p","validation":{"command":"true"}}"#,
        );
        let runner = Runner {
            provider: ProviderName::OpenAI,
            model: "gpt-4o-mini".into(),
            api_key: String::new(),
            tasks_dir: dir.path().into(),
            max_turns: None,
            dry_run: true,
            pricing: load_pricing(Some("default")).unwrap(),
        };
        let run = runner.run(&s(&["ok", "gone"])).await;
        let statuses: Vec<&str> = run.tasks.iter().map(|t| t.status.as_str()).collect();
        assert_eq!(statuses, vec!["skipped", "error"]);
        assert_eq!((run.summary.total, run.summary.passed), (2, 0));
        assert_eq!(run.category_breakdown["testing"].total, 1);
        assert_eq!(run.pricing_source, "configured");

        // Stored runs round-trip and are listed newest first.
        let store = Store {
            dir: dir.path().join("results"),
        };
        store.save(&run).unwrap();
        let mut later = run.clone();
        later.id = "run_later".into();
        later.created_at = "9999".into();
        store.save(&later).unwrap();
        let ids: Vec<String> = store.list().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, vec!["run_later".to_string(), run.id.clone()]);
        assert!(format_run(&run).contains("  skipped ok"));
        assert!(format_comparison(&run, &later).contains("success rate: 0% → 0% (Δ +0.00)"));
    }

    #[test]
    fn prices_by_exact_id_then_longest_prefix() {
        let pricing = load_pricing(Some("default")).unwrap();
        assert_eq!(
            price_for(&pricing, "gpt-4o-mini").unwrap().input_per_m_tok,
            0.15
        );
        assert_eq!(
            price_for(&pricing, "gpt-4o-mini-2024")
                .unwrap()
                .input_per_m_tok,
            0.15
        );
        assert!(price_for(&pricing, "mystery").is_none());
        let tokens = Tokens {
            input_tokens: Some(1_000_000),
            output_tokens: Some(500_000),
            total_tokens: None,
        };
        assert_eq!(
            cost_of(&tokens, price_for(&pricing, "gpt-4o")).total_cost,
            Some(7.5)
        );
        assert!(load_pricing(Some("nope")).is_err());
    }
}
