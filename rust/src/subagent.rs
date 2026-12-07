//! Sub-agents and orchestration. `delegate_to_agent` runs one self-contained
//! task in a child agent; `orchestrate_tasks` runs a dependency graph of them,
//! independent tasks in parallel. Both are ordinary tools to the model, but
//! the Runtime executes them itself so a child inherits the live provider,
//! gate and security policy without a reference cycle.
//!
//! A child gets only what is handed to it: a role's instructions, the task
//! (plus explicit context), a filtered view of the parent's tools and
//! optional skills. It never sees the parent conversation, never delegates
//! further, and writes neither the session nor memory. The parent sees a
//! structured result, never the child's transcript.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent::ChatMessage;
use crate::agent::registry::{Tool, ToolContext, ToolRegistry, parse_input};
use crate::config::{AgentConfig, ProviderName};
use crate::context::ContextManager;
use crate::credentials::Credentials;
use crate::observability::metric;
use crate::providers::create_provider;
use crate::runtime::{AgentEvent, RunStatus, Runtime};

pub const DELEGATE: &str = "delegate_to_agent";
pub const ORCHESTRATE: &str = "orchestrate_tasks";

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_MAX_TURNS: usize = 10;
const MAX_TASKS: usize = 20;
const DEFAULT_CONCURRENCY: usize = 3;
const MAX_CONCURRENCY: usize = 8;
const DEFAULT_PLAN_TIMEOUT_MS: u64 = 300_000;

pub struct Role {
    pub name: &'static str,
    pub system: &'static str,
    pub tools: &'static [&'static str],
}

const ALL_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "run_bash",
    "glob",
    "grep",
];
const READ_ONLY: &[&str] = &["read_file", "glob", "grep"];

/// Thin presets: instructions and a tool allowlist, nothing else.
pub const ROLES: &[Role] = &[
    Role {
        name: "general",
        system: "You are a focused sub-agent. Complete the delegated task using the tools available to you. Be concrete and concise; report only what matters for the task.",
        tools: ALL_TOOLS,
    },
    Role {
        name: "researcher",
        system: "You are a research sub-agent. Investigate the codebase and report findings with concrete file paths and line references. You are read-only: never modify files or run mutating commands.",
        tools: READ_ONLY,
    },
    Role {
        name: "coder",
        system: "You are an implementation sub-agent. Make the smallest correct change that completes the task. Prefer editing existing files over creating new ones, and keep the codebase consistent.",
        tools: ALL_TOOLS,
    },
    Role {
        name: "reviewer",
        system: "You are a code review sub-agent. Identify correctness, clarity and maintainability problems, ordered by severity, each with a file reference and a concrete suggestion. You are read-only: do not modify anything.",
        tools: READ_ONLY,
    },
    Role {
        name: "debugger",
        system: "You are a debugging sub-agent. Reproduce the failure, isolate the root cause, and explain it precisely. You may run read-only shell commands to inspect the system; ask before changing anything.",
        tools: &["read_file", "glob", "grep", "run_bash"],
    },
    Role {
        name: "planner",
        system: "You are a planning sub-agent. Explore first, then produce an ordered, concrete plan: the files to touch, the change in each, and the risks. You are read-only: produce the plan, do not implement it.",
        tools: READ_ONLY,
    },
    Role {
        name: "security-reviewer",
        system: "You are a security review sub-agent. Look for injection, authentication and authorization flaws, unsafe input handling, secret leakage, and dependency risk. Report each finding with severity, a file reference, and a remediation. You are read-only: never modify files or exfiltrate secrets.",
        tools: READ_ONLY,
    },
];

fn role_names() -> String {
    let mut names: Vec<&str> = ROLES.iter().map(|r| r.name).collect();
    names.sort();
    names.join(", ")
}

/// What one child should do. Shared by both tools' inputs.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Spec {
    pub task: String,
    pub role: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub skills: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    pub max_turns: Option<usize>,
    pub timeout_ms: Option<u64>,
}

/// Everything the parent hands over besides the task. Nothing else crosses.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Handoff {
    pub relevant_context: Option<String>,
    pub files: Vec<String>,
    pub constraints: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DelegateInput {
    #[serde(flatten)]
    spec: Spec,
    relevant_context: Option<String>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    constraints: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTask {
    pub id: String,
    #[serde(flatten)]
    pub spec: Spec,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub max_retries: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    FailFast,
    #[default]
    Continue,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub tasks: Vec<PlanTask>,
    pub max_concurrency: Option<usize>,
    #[serde(default)]
    pub failure_strategy: Strategy,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubAgentResult {
    pub completed: bool,
    /// The child's final text, never its transcript.
    pub summary: String,
    pub role: String,
    pub model: Option<(String, String)>,
    pub turns: Option<usize>,
    pub actions: Vec<String>,
    pub files_changed: Vec<String>,
    pub errors: Vec<String>,
}

impl SubAgentResult {
    fn refused(role: &str, error: String) -> Self {
        Self {
            role: role.into(),
            errors: vec![error],
            ..Default::default()
        }
    }

    /// The compact handoff the parent model reads.
    pub fn render(&self) -> String {
        let mut lines = vec![format!(
            "sub-agent {}",
            if self.completed {
                "completed"
            } else {
                "failed"
            }
        )];
        lines.push(format!("role: {}", self.role));
        if let Some((provider, model)) = &self.model {
            lines.push(format!("model: {provider} / {model}"));
        }
        if let Some(turns) = self.turns {
            lines.push(format!("turns: {turns}"));
        }
        lines.push(String::new());
        lines.push(self.summary.clone());
        if !self.actions.is_empty() {
            lines.push(format!("\ntools used: {}", self.actions.join(", ")));
        }
        if !self.files_changed.is_empty() {
            lines.push(format!("files changed: {}", self.files_changed.join(", ")));
        }
        if !self.errors.is_empty() {
            let list: Vec<String> = self.errors.iter().map(|e| format!("- {e}")).collect();
            lines.push(format!("\nerrors:\n{}", list.join("\n")));
        }
        lines.join("\n")
    }
}

/// The task plus only what the parent explicitly handed over.
pub fn build_task(task: &str, handoff: Option<&Handoff>) -> String {
    let mut parts = vec![task.trim().to_string()];
    let Some(h) = handoff else {
        return parts.join("\n");
    };
    let list = |items: &[String]| {
        items
            .iter()
            .map(|i| format!("- {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    if let Some(context) = h.relevant_context.as_deref().filter(|c| !c.is_empty()) {
        parts.push(format!("\nContext:\n{context}"));
    }
    if !h.files.is_empty() {
        parts.push(format!("\nRelevant files:\n{}", list(&h.files)));
    }
    if !h.constraints.is_empty() {
        parts.push(format!("\nConstraints:\n{}", list(&h.constraints)));
    }
    parts.join("\n")
}

/// All problems with a plan; a rejected plan never starts a child.
pub fn validate_plan(plan: &Plan) -> Result<(), Vec<String>> {
    let tasks = &plan.tasks;
    if tasks.is_empty() {
        return Err(vec!["plan has no tasks".into()]);
    }
    let mut errors = Vec::new();
    if tasks.len() > MAX_TASKS {
        errors.push(format!(
            "plan has {} tasks; at most {MAX_TASKS} are allowed",
            tasks.len()
        ));
    }
    let mut ids = HashSet::new();
    for task in tasks {
        if task.id.is_empty() {
            errors.push("a task is missing an id".into());
            continue;
        }
        if !ids.insert(task.id.as_str()) {
            errors.push(format!("duplicate task id \"{}\"", task.id));
        }
        if task.spec.task.trim().is_empty() {
            errors.push(format!(
                "task \"{}\" is missing a task description",
                task.id
            ));
        }
    }
    for task in tasks {
        for dep in &task.dependencies {
            if *dep == task.id {
                errors.push(format!("task \"{}\" depends on itself", task.id));
            } else if !ids.contains(dep.as_str()) {
                errors.push(format!(
                    "task \"{}\" depends on unknown task \"{dep}\"",
                    task.id
                ));
            }
        }
    }
    if let Some(cycle) = find_cycle(tasks) {
        errors.push(format!("dependency cycle: {}", cycle.join(" → ")));
    }
    if plan.max_concurrency == Some(0) {
        errors.push("maxConcurrency must be at least 1".into());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// The first dependency cycle, as a path ending where it started.
fn find_cycle(tasks: &[PlanTask]) -> Option<Vec<String>> {
    fn visit<'a>(
        id: &'a str,
        tasks: &'a [PlanTask],
        done: &mut HashSet<&'a str>,
        path: &mut Vec<&'a str>,
    ) -> Option<Vec<String>> {
        if let Some(start) = path.iter().position(|p| *p == id) {
            let mut cycle: Vec<String> = path[start..].iter().map(|s| s.to_string()).collect();
            cycle.push(id.into());
            return Some(cycle);
        }
        if done.contains(id) {
            return None;
        }
        path.push(id);
        let deps = tasks
            .iter()
            .find(|t| t.id == id)
            .map_or(&[][..], |t| &t.dependencies);
        for dep in deps.iter().filter(|d| *d != id) {
            if let Some(cycle) = visit(dep, tasks, done, path) {
                return Some(cycle);
            }
        }
        path.pop();
        done.insert(id);
        None
    }
    let mut done = HashSet::new();
    tasks
        .iter()
        .find_map(|t| visit(&t.id, tasks, &mut done, &mut Vec::new()))
}

static NOT_RETRYABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)abort|cancel|401|403|unauthoriz|forbidden|invalid api key|authentication")
        .unwrap()
});
static RETRYABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)rate.?limit|429|too many requests|quota exceeded|timed? ?out|timeout|deadline exceeded|404|overloaded|503|service unavailable|capacity|temporar|unavailable|econnreset|econnrefused|enotfound|socket hang up|network|dns").unwrap()
});

/// Transient failures only; auth and cancellation are checked first.
pub fn is_retryable(error: &str) -> bool {
    !NOT_RETRYABLE.is_match(error) && RETRYABLE.is_match(error)
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_millis((1_000u64 << attempt.saturating_sub(1).min(3)).min(8_000))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TaskStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    Skipped,
}

impl TaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskState {
    pub status: TaskStatus,
    pub result: Option<SubAgentResult>,
    pub error: Option<String>,
}

/// A dependent task sees its dependencies' results, not their transcripts.
fn dependency_handoff(
    task: &PlanTask,
    tasks: &[PlanTask],
    states: &[TaskState],
) -> Option<Handoff> {
    let mut lines = Vec::new();
    let mut files = Vec::new();
    for dep in &task.dependencies {
        let Some(i) = tasks.iter().position(|t| t.id == *dep) else {
            continue;
        };
        let Some(sub) = &states[i].result else {
            continue;
        };
        lines.push(format!("## {dep} ({})", states[i].status.as_str()));
        if !sub.summary.is_empty() {
            lines.push(sub.summary.clone());
        }
        for file in &sub.files_changed {
            lines.push(format!("- changed: {file}"));
            files.push(file.clone());
        }
        for error in &sub.errors {
            lines.push(format!("- error: {error}"));
        }
        lines.push(String::new());
    }
    (!lines.is_empty()).then(|| Handoff {
        relevant_context: Some(lines.join("\n").trim().to_string()),
        files,
        constraints: Vec::new(),
    })
}

/// One line per task for the parent.
pub fn summarize(tasks: &[PlanTask], states: &[TaskState], status: &str) -> String {
    let count = |s: TaskStatus| states.iter().filter(|t| t.status == s).count();
    let mut lines = vec![format!(
        "orchestration {status} — {} completed, {} failed, {} skipped, {} cancelled (of {})",
        count(TaskStatus::Completed),
        count(TaskStatus::Failed),
        count(TaskStatus::Skipped),
        count(TaskStatus::Cancelled),
        states.len()
    )];
    let first_line = |text: &str| -> String {
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        match crate::agent::truncate_chars(line, 297) {
            Some(cut) if line.chars().count() > 300 => format!("{cut}..."),
            _ => line.to_string(),
        }
    };
    for (task, state) in tasks.iter().zip(states) {
        lines.push(format!("\n{}: {}", task.id, state.status.as_str()));
        if let Some(summary) = state
            .result
            .as_ref()
            .map(|r| &r.summary)
            .filter(|s| !s.is_empty())
        {
            lines.push(format!("  {}", first_line(summary)));
        }
        if let Some(error) = &state.error {
            lines.push(format!("  {}", first_line(error)));
        }
    }
    lines.join("\n")
}

fn aggregate(states: &[TaskState], timed_out: bool) -> &'static str {
    let completed = states
        .iter()
        .filter(|s| s.status == TaskStatus::Completed)
        .count();
    let cancelled = states.iter().any(|s| s.status == TaskStatus::Cancelled);
    match completed {
        c if c == states.len() => "completed",
        0 if cancelled || timed_out => "cancelled",
        0 => "failed",
        _ => "partial",
    }
}

type Notify<'a> = &'a (dyn Fn(String) + Sync);

impl Runtime {
    /// Execute an agent tool call; the arguments were already validated.
    pub(crate) async fn run_agent_tool(
        &self,
        name: &str,
        args: Value,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> String {
        let sink = Mutex::new(on_event);
        let notify = |text: String| (sink.lock().unwrap())(AgentEvent::Notice(text));
        if name == DELEGATE {
            let input: DelegateInput = match parse_input(&args) {
                Ok(input) => input,
                Err(e) => return format!("Error: {e}"),
            };
            let handoff = Handoff {
                relevant_context: input.relevant_context,
                files: input.files,
                constraints: input.constraints,
            };
            return self
                .delegate(&input.spec, Some(&handoff), &notify)
                .await
                .render();
        }
        match parse_input::<Plan>(&args) {
            Ok(plan) => self.orchestrate(&plan, &notify).await,
            Err(e) => format!("Error: {e}"),
        }
    }

    /// Run one child to completion. Never fails the parent: every problem is
    /// reported in the result. Boxed so the recursion (a child runs the loop
    /// that is calling it) has a nameable, `Send` type.
    pub(crate) fn delegate<'a>(
        &'a self,
        spec: &'a Spec,
        handoff: Option<&'a Handoff>,
        notify: Notify<'a>,
    ) -> Pin<Box<dyn Future<Output = SubAgentResult> + Send + 'a>> {
        Box::pin(self.delegate_inner(spec, handoff, notify))
    }

    async fn delegate_inner(
        &self,
        spec: &Spec,
        handoff: Option<&Handoff>,
        notify: Notify<'_>,
    ) -> SubAgentResult {
        let role_name = spec
            .role
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "general".into());
        let refuse = |error: String| SubAgentResult::refused(&role_name, error);
        if spec.task.trim().is_empty() {
            return refuse("sub-agent spec is missing a task".into());
        }
        let Some(role) = ROLES.iter().find(|r| r.name == role_name) else {
            return refuse(format!(
                "unknown role \"{role_name}\" — expected one of {}",
                role_names()
            ));
        };

        // Provider/model: an explicit override, otherwise the parent's.
        let parent = ProviderName::parse(self.provider.name());
        let provider = match spec.provider.as_deref() {
            Some(id) => match ProviderName::parse(id) {
                Some(p) => p,
                None => {
                    return refuse(format!(
                        "unknown provider \"{id}\" — expected openai, anthropic, gemini or glm"
                    ));
                }
            },
            None => parent.unwrap_or(ProviderName::OpenAI),
        };
        let model = spec.model.clone().unwrap_or_else(|| {
            if Some(provider) == parent {
                self.provider.model().to_string()
            } else {
                provider.default_model().to_string()
            }
        });
        let llm = if Some(provider) == parent && model == self.provider.model() {
            self.provider.clone()
        } else {
            // Credentials come from the store; a child never supplies one.
            let Some((api_key, _)) = Credentials::default().resolve(provider) else {
                return refuse(format!(
                    "sub-agent cannot use {}: provider is not configured",
                    provider.as_str()
                ));
            };
            Arc::from(create_provider(&AgentConfig {
                provider,
                model: model.clone(),
                api_key,
                security_mode: self.security.mode(),
            }))
        };

        // Tools: a filtered view of the parent's, never the agent tools.
        let mut errors = Vec::new();
        let mut registry = ToolRegistry::new();
        let wanted: Vec<String> = spec
            .tools
            .clone()
            .unwrap_or_else(|| role.tools.iter().map(|t| t.to_string()).collect());
        for name in wanted {
            if name == DELEGATE || name == ORCHESTRATE {
                errors.push(format!("{name} is not available to sub-agents"));
            } else if let Some(tool) = self.registry.get(&name) {
                let _ = registry.register(tool);
            } else {
                errors.push(format!("unknown tool \"{name}\""));
            }
        }
        if registry.specs().is_empty() {
            let detail = if errors.is_empty() {
                String::new()
            } else {
                format!(" — {}", errors.join("; "))
            };
            return refuse(format!("no usable tools for role \"{role_name}\"{detail}"));
        }

        let mut context = ContextManager::default();
        for name in spec.skills.iter().flatten() {
            match self.skills.get(name) {
                Some(skill) => context.add_skill(&skill.name, &skill.instructions),
                None => errors.push(format!("unknown skill \"{name}\"")),
            }
        }

        let child = Runtime {
            provider: llm,
            registry: Arc::new(registry),
            gate: self.gate.clone(),
            security: self.security.clone(),
            context: Arc::new(Mutex::new(context)),
            memory: self.memory.clone(),
            session: self.session.clone(),
            skills: self.skills.clone(),
            cwd: self.cwd.clone(),
            max_turns: spec
                .max_turns
                .filter(|n| *n > 0)
                .unwrap_or(DEFAULT_MAX_TURNS),
            reasoning_effort: self.reasoning_effort,
            persist: false,
            obs: self.obs.clone(),
            execution: format!("{}/subagent:{role_name}", self.execution),
        };
        self.obs.count(metric::SUBAGENTS, 1);
        notify(format!(
            "agent · {role_name} started ({} / {model})",
            provider.as_str()
        ));

        let mut history = vec![
            ChatMessage::system(role.system),
            ChatMessage::user(build_task(&spec.task, handoff)),
        ];
        let (mut actions, mut files_changed) = (Vec::new(), Vec::new());
        let timeout_ms = spec.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        let outcome = {
            let mut on_event = |event: AgentEvent| match event {
                AgentEvent::ToolStart {
                    tool_name,
                    args_json,
                    ..
                } => {
                    if matches!(tool_name.as_str(), "write_file" | "edit_file")
                        && let Some(path) = serde_json::from_str::<Value>(&args_json)
                            .ok()
                            .and_then(|a| a["path"].as_str().map(str::to_string))
                    {
                        files_changed.push(path);
                    }
                    notify(format!("agent · {role_name} → {tool_name}"));
                    actions.push(tool_name);
                }
                AgentEvent::ToolDenied {
                    tool_name, reason, ..
                } => errors.push(format!("permission denied for {tool_name}: {reason}")),
                AgentEvent::ToolFailed {
                    tool_name, error, ..
                } => errors.push(format!("{tool_name} failed: {error}")),
                _ => {}
            };
            tokio::time::timeout(
                Duration::from_millis(timeout_ms),
                child.run(&mut history, &mut on_event),
            )
            .await
        };

        let summary = history
            .iter()
            .rev()
            .find_map(|m| match m {
                ChatMessage::Assistant(a) if !a.content.trim().is_empty() => {
                    Some(a.content.clone())
                }
                _ => None,
            })
            .unwrap_or_default();
        let mut result = SubAgentResult {
            completed: false,
            summary,
            role: role_name.clone(),
            model: Some((provider.as_str().into(), model)),
            turns: None,
            actions,
            files_changed,
            errors,
        };
        match outcome {
            Err(_) => result.errors.push(format!(
                "sub-agent execution timed out after {timeout_ms}ms"
            )),
            Ok(outcome) => {
                result.turns = Some(outcome.turns);
                match outcome.status {
                    RunStatus::Completed => {
                        result.completed = true;
                        if result.summary.is_empty() {
                            result.summary = "(no output)".into();
                        }
                    }
                    RunStatus::Failed => result
                        .errors
                        .push(outcome.error.unwrap_or_else(|| "sub-agent failed".into())),
                }
            }
        }
        if !result.completed {
            self.obs.count(metric::SUBAGENTS_FAILED, 1);
        }
        notify(format!(
            "agent · {role_name} {}",
            if result.completed {
                "completed"
            } else {
                "failed"
            }
        ));
        result
    }

    async fn run_task(
        &self,
        task: &PlanTask,
        handoff: Option<Handoff>,
        notify: Notify<'_>,
    ) -> TaskState {
        notify(format!("agent · task {} started", task.id));
        let mut attempt = 1;
        loop {
            let sub = self.delegate(&task.spec, handoff.as_ref(), notify).await;
            if sub.completed {
                notify(format!("agent · task {} completed", task.id));
                return TaskState {
                    status: TaskStatus::Completed,
                    result: Some(sub),
                    error: None,
                };
            }
            let error = if sub.errors.is_empty() {
                "sub-agent failed".to_string()
            } else {
                sub.errors.join("; ")
            };
            if attempt <= task.max_retries && is_retryable(&error) {
                notify(format!(
                    "agent · task {} retrying (attempt {})",
                    task.id,
                    attempt + 1
                ));
                tokio::time::sleep(backoff(attempt)).await;
                attempt += 1;
                continue;
            }
            notify(format!("agent · task {} failed", task.id));
            return TaskState {
                status: TaskStatus::Failed,
                result: Some(sub),
                error: Some(error),
            };
        }
    }

    /// Run a plan: ready tasks start as slots free up; a task whose
    /// dependency did not complete is skipped. Returns the digest.
    pub(crate) async fn orchestrate(&self, plan: &Plan, notify: Notify<'_>) -> String {
        if let Err(errors) = validate_plan(plan) {
            return format!("plan rejected: {}", errors.join("; "));
        }
        let tasks = &plan.tasks;
        let concurrency = plan
            .max_concurrency
            .unwrap_or(DEFAULT_CONCURRENCY)
            .clamp(1, MAX_CONCURRENCY);
        let fail_fast = plan.failure_strategy == Strategy::FailFast;
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(plan.timeout_ms.unwrap_or(DEFAULT_PLAN_TIMEOUT_MS));
        let mut states = vec![
            TaskState {
                status: TaskStatus::Pending,
                result: None,
                error: None
            };
            tasks.len()
        ];
        let index = |id: &str| tasks.iter().position(|t| t.id == id);
        let mut running = FuturesUnordered::new();
        let (mut stopping, mut timed_out) = (false, false);

        loop {
            stopping |= fail_fast && states.iter().any(|s| s.status == TaskStatus::Failed);
            for (i, task) in tasks.iter().enumerate() {
                if stopping || states[i].status != TaskStatus::Pending {
                    continue;
                }
                let broken = task.dependencies.iter().filter_map(|d| index(d)).any(|d| {
                    matches!(
                        states[d].status,
                        TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Skipped
                    )
                });
                if broken {
                    states[i].status = TaskStatus::Skipped;
                    states[i].error =
                        Some("skipped: a dependency did not complete successfully".into());
                    notify(format!("agent · task {} skipped", task.id));
                    stopping |= fail_fast;
                }
            }
            for (i, task) in tasks.iter().enumerate() {
                if stopping || running.len() >= concurrency {
                    break;
                }
                let ready = task
                    .dependencies
                    .iter()
                    .filter_map(|d| index(d))
                    .all(|d| states[d].status == TaskStatus::Completed);
                if states[i].status == TaskStatus::Pending && ready {
                    states[i].status = TaskStatus::Running;
                    let handoff = dependency_handoff(task, tasks, &states);
                    running.push(async move { (i, self.run_task(task, handoff, notify).await) });
                }
            }
            if running.is_empty() {
                break;
            }
            tokio::select! {
                Some((i, state)) = running.next() => states[i] = state,
                _ = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    break;
                }
            }
        }
        // Dropping the in-flight futures cancels those children.
        drop(running);
        for (task, state) in tasks.iter().zip(states.iter_mut()) {
            if matches!(state.status, TaskStatus::Pending | TaskStatus::Running) {
                state.status = TaskStatus::Cancelled;
                state.error = Some(
                    if timed_out {
                        "cancelled: orchestration timed out"
                    } else {
                        "cancelled: execution stopped"
                    }
                    .into(),
                );
                notify(format!("agent · task {} cancelled", task.id));
            }
        }
        summarize(tasks, &states, aggregate(&states, timed_out))
    }
}

/// The model-facing side of an agent tool; the Runtime executes it.
struct AgentTool {
    name: &'static str,
    description: &'static str,
    schema: Value,
}

#[async_trait]
impl Tool for AgentTool {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn parameters(&self) -> Value {
        self.schema.clone()
    }
    /// Starting an agent changes nothing; every mutating call a child makes
    /// still passes the Permission Gate.
    fn mutating(&self) -> bool {
        false
    }
    fn validate(&self, args: &Value) -> Result<(), String> {
        if self.name == DELEGATE {
            let input: DelegateInput = parse_input(args)?;
            if input.spec.task.trim().is_empty() {
                return Err("task: must contain at least 1 character".into());
            }
        } else {
            let plan: Plan = parse_input(args)?;
            if plan.tasks.is_empty() {
                return Err("tasks: must contain at least 1 item".into());
            }
        }
        Ok(())
    }
    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> anyhow::Result<String> {
        anyhow::bail!("{} runs inside the agent loop", self.name)
    }
}

fn spec_properties() -> Value {
    json!({
        "task": { "type": "string", "description": "Self-contained task for the sub-agent. Include everything it needs to know." },
        "role": { "type": "string", "description": format!("Role preset: {}. Defaults to \"general\".", role_names()) },
        "provider": { "type": "string", "description": "Provider override (openai, anthropic, gemini, glm). Inherits the parent's when omitted." },
        "model": { "type": "string", "description": "Model override. Inherits the parent's when omitted." },
        "skills": { "type": "array", "items": { "type": "string" }, "description": "Skill names to load into the sub-agent." },
        "tools": { "type": "array", "items": { "type": "string" }, "description": "Tool allowlist. Defaults to the role's allowlist." },
        "maxTurns": { "type": "integer", "minimum": 1, "description": "Maximum agent turns." },
        "timeoutMs": { "type": "integer", "minimum": 1, "description": "Timeout in milliseconds." },
    })
}

/// The agent tools, for the parent's registry only.
pub fn register(registry: &mut ToolRegistry) {
    let mut delegate = spec_properties();
    delegate["relevantContext"] = json!({ "type": "string", "description": "Background the sub-agent cannot infer from the task alone." });
    delegate["files"] = json!({ "type": "array", "items": { "type": "string" }, "description": "Files the sub-agent should look at." });
    delegate["constraints"] = json!({ "type": "array", "items": { "type": "string" }, "description": "Hard rules for this delegation." });

    let mut task = spec_properties();
    task["id"] = json!({ "type": "string", "description": "Unique id inside this plan, referenced by dependencies" });
    task["dependencies"] = json!({ "type": "array", "items": { "type": "string" }, "description": "Ids of tasks that must complete successfully before this one starts" });
    task["maxRetries"] =
        json!({ "type": "integer", "minimum": 0, "description": "Retries for transient failures" });

    let tools = [
        AgentTool {
            name: DELEGATE,
            description: "Delegate a self-contained task to a Sub-Agent with its own context, tools and (optionally) its own model. Returns a concise structured result.",
            schema: json!({ "type": "object", "properties": delegate, "required": ["task"] }),
        },
        AgentTool {
            name: ORCHESTRATE,
            description: "Run a plan of related tasks as Sub-Agents. Independent tasks execute in parallel; tasks with dependencies wait for them. Returns a concise result per task. Use delegate_to_agent for a single self-contained task.",
            schema: json!({
                "type": "object",
                "properties": {
                    "tasks": { "type": "array", "minItems": 1, "description": "The task graph. Independent tasks run in parallel.",
                               "items": { "type": "object", "properties": task, "required": ["id", "task"] } },
                    "maxConcurrency": { "type": "integer", "minimum": 1, "description": "How many sub-agents may run at once (default 3, max 8)" },
                    "failureStrategy": { "type": "string", "enum": ["fail-fast", "continue"], "description": "continue (default) keeps independent tasks running after a failure" },
                    "timeoutMs": { "type": "integer", "minimum": 1, "description": "Budget for the whole plan" },
                },
                "required": ["tasks"],
            }),
        },
    ];
    for tool in tools {
        let _ = registry.register(Arc::new(tool));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(tasks: Value) -> Plan {
        serde_json::from_value(json!({ "tasks": tasks })).unwrap()
    }

    #[test]
    fn validates_plans_before_running_anything() {
        assert_eq!(
            validate_plan(&plan(json!([]))).unwrap_err(),
            vec!["plan has no tasks"]
        );
        let errors = validate_plan(&plan(json!([
            {"id": "a", "task": "t", "dependencies": ["b"]},
            {"id": "b", "task": " ", "dependencies": ["c", "a"]},
            {"id": "a", "task": "t"},
            {"id": "", "task": "t"},
        ])))
        .unwrap_err();
        assert_eq!(
            errors,
            vec![
                "task \"b\" is missing a task description",
                "duplicate task id \"a\"",
                "a task is missing an id",
                "task \"b\" depends on unknown task \"c\"",
                "dependency cycle: a → b → a",
            ]
        );
        assert!(
            validate_plan(&plan(
                json!([{"id": "a", "task": "t"}, {"id": "b", "task": "t", "dependencies": ["a"]}])
            ))
            .is_ok()
        );
    }

    #[test]
    fn classifies_retryable_errors() {
        assert!(is_retryable("429 Too Many Requests"));
        assert!(is_retryable("sub-agent execution timed out after 5ms"));
        assert!(!is_retryable("401 invalid api key"));
        assert!(!is_retryable("unknown role \"x\""));
        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(9), Duration::from_secs(8));
    }

    #[test]
    fn builds_the_task_from_explicit_handoff_only() {
        let handoff = Handoff {
            relevant_context: Some("ctx".into()),
            files: vec!["a.rs".into()],
            constraints: vec![],
        };
        assert_eq!(
            build_task(" do it ", Some(&handoff)),
            "do it\n\nContext:\nctx\n\nRelevant files:\n- a.rs"
        );
        assert_eq!(build_task("do it", None), "do it");
    }
}
