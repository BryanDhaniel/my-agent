//! The Agent Loop: ask the model, run the Tool Calls it requests, feed the
//! results back, until it answers without calling a tool.

use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt;
use serde_json::{Value, json};

use crate::agent::registry::{ToolContext, ToolRegistry};
use crate::agent::tools::default_registry;
use crate::agent::{AssistantMessage, ChatMessage, ToolCallRequest, truncate_chars};
use crate::config::AgentConfig;
use crate::context::Summary;
use crate::context::{ContextManager, MemoryContext};
use crate::memory::{MemoryManager, StoreResult, extract_candidates};
use crate::observability::{Observability, metric};
use crate::permissions::{PermissionDecision, PermissionGate, PermissionRequest};
use crate::providers::create_provider;
use crate::providers::{Provider, ReasoningEffort, StreamEvent, StreamOptions, TokenUsage};
use crate::security::{SecurityManager, SecurityPolicy};
use crate::session::SessionLog;
use crate::skills::SkillRegistry;
use std::sync::Mutex;

pub const MAX_TURNS: usize = 25;

/// The native tools plus the agent tools; children get a filtered view.
fn parent_registry() -> ToolRegistry {
    let mut registry = default_registry();
    crate::subagent::register(&mut registry);
    registry
}
const MAX_TOOL_RESULT_CHARS: usize = 8_000;
/// How many memories a single run may bring into context.
const MEMORY_TOP_K: usize = 8;

// Fields the REPL does not print are read through Debug by --debug.
#[allow(dead_code)]
#[derive(Debug)]
pub enum AgentEvent {
    LlmRequested {
        turn: usize,
    },
    TextDelta(String),
    LlmCompleted {
        turn: usize,
        usage: Option<TokenUsage>,
    },
    AssistantMessage(AssistantMessage),
    ToolStart {
        call_id: String,
        tool_name: String,
        args_json: String,
    },
    ToolDenied {
        call_id: String,
        tool_name: String,
        reason: String,
    },
    ToolFailed {
        call_id: String,
        tool_name: String,
        error: String,
    },
    ToolResult {
        call_id: String,
        tool_name: String,
        output: String,
    },
    Error(String),
    /// Memory/context bookkeeping, for display only.
    Notice(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RunStatus {
    Completed,
    Failed,
}

#[derive(Debug)]
pub struct RunOutcome {
    pub status: RunStatus,
    pub turns: usize,
    pub error: Option<String>,
}

/// Everything one run needs. Cheap to clone, so a run can move onto its own task.
#[derive(Clone)]
pub struct Runtime {
    pub provider: Arc<dyn Provider>,
    pub registry: Arc<ToolRegistry>,
    pub gate: Arc<dyn PermissionGate>,
    /// Checked before the gate; a policy denial cannot be approved away.
    pub security: Arc<SecurityManager>,
    /// Decides what each request carries; shared across runs.
    pub context: Arc<Mutex<ContextManager>>,
    /// Durable project knowledge; outlives conversations.
    pub memory: Arc<Mutex<MemoryManager>>,
    /// Where completed runs are recorded.
    pub session: Arc<Mutex<SessionLog>>,
    /// The project's skills; `/name` activates one.
    pub skills: Arc<SkillRegistry>,
    pub cwd: PathBuf,
    pub max_turns: usize,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// False for sub-agents: they write neither the session nor memory.
    pub persist: bool,
    /// Shared by a run and its sub-agents.
    pub obs: Arc<Observability>,
    /// This agent's place in the execution tree, for the log.
    pub execution: String,
}

impl Runtime {
    /// Everything a run needs in `cwd`, writing to `session`; `summary` is
    /// the compaction a resumed session carried.
    pub fn new(
        cfg: &AgentConfig,
        gate: Arc<dyn PermissionGate>,
        cwd: PathBuf,
        session: SessionLog,
        summary: Option<Summary>,
    ) -> Self {
        let mut context = ContextManager::default();
        context.restore(summary);
        Self {
            provider: Arc::from(create_provider(cfg)),
            registry: Arc::new(parent_registry()),
            gate,
            security: Arc::new(SecurityManager::new(SecurityPolicy::default_for(
                &cwd,
                cfg.security_mode,
            ))),
            context: Arc::new(Mutex::new(context)),
            memory: Arc::new(Mutex::new(MemoryManager::load(&cwd))),
            session: Arc::new(Mutex::new(session)),
            skills: Arc::new(SkillRegistry::load(&cwd)),
            cwd,
            max_turns: MAX_TURNS,
            reasoning_effort: None,
            persist: true,
            obs: Arc::default(),
            execution: "main".into(),
        }
    }

    /// Start the project's MCP servers and offer their tools. Configuring a
    /// server is the consent that allowlists its tools for the security
    /// policy; each call still passes the Permission Gate. Returns one line
    /// per server, plus any tool that could not be registered.
    pub async fn attach_mcp(&mut self) -> Vec<String> {
        let (tools, mut lines) =
            crate::mcp::connect_all(&self.cwd, &self.security.safe_env()).await;
        if tools.is_empty() {
            return lines;
        }
        let mut registry = parent_registry();
        let mut policy = SecurityPolicy::default_for(&self.cwd, self.security.mode());
        for tool in tools {
            let name = tool.name();
            match registry.register(tool) {
                Ok(()) => policy.mcp.allowed_tools.push(name.into()),
                Err(e) => lines.push(format!("mcp · {e}")),
            }
        }
        self.registry = Arc::new(registry);
        self.security = Arc::new(SecurityManager::new(policy));
        lines
    }

    /// Run until the model stops calling tools. Messages it produces are
    /// appended to `history` as they happen. Cancel by dropping the future;
    /// the caller then owns restoring `history` to a consistent state.
    pub async fn run(
        &self,
        history: &mut Vec<ChatMessage>,
        sink: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> RunOutcome {
        let started = std::time::Instant::now();
        if self.persist {
            self.obs.count(metric::RUNS, 1);
        }
        self.obs.emit(
            "run.started",
            &self.execution,
            json!({ "provider": self.provider.name(), "model": self.provider.model() }),
        );
        let mut observed = |event: AgentEvent| {
            self.obs.observe(&self.execution, &event);
            sink(event)
        };
        let outcome = self.run_loop(history, &mut observed).await;
        let failed = outcome.status == RunStatus::Failed;
        if failed && self.persist {
            self.obs.count(metric::RUNS_FAILED, 1);
        }
        self.obs.emit(
            if failed {
                "run.failed"
            } else {
                "run.completed"
            },
            &self.execution,
            json!({
                "turns": outcome.turns,
                "durationMs": started.elapsed().as_millis() as u64,
                "error": outcome.error,
            }),
        );
        outcome
    }

    async fn run_loop(
        &self,
        history: &mut Vec<ChatMessage>,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> RunOutcome {
        let fail = |turns, error: String| RunOutcome {
            status: RunStatus::Failed,
            turns,
            error: Some(error),
        };

        let start = history
            .iter()
            .rposition(|m| matches!(m, ChatMessage::User { .. }))
            .unwrap_or(history.len());
        // `/skill rest`: the skill's instructions become context for the
        // rest of the conversation and only `rest` stays in the transcript.
        if let Some(ChatMessage::User { content }) = history.get_mut(start)
            && let Some((skill, ask)) = self.skills.expand(content)
        {
            self.context
                .lock()
                .unwrap()
                .add_skill(&skill.name, &skill.instructions);
            on_event(AgentEvent::Notice(format!(
                "skill · {} activated",
                skill.name
            )));
            *content = ask;
        }
        let task = history
            .get(start)
            .map_or("", ChatMessage::content)
            .to_string();
        self.prepare_context(&task, on_event);

        for turn in 0..self.max_turns {
            on_event(AgentEvent::LlmRequested { turn });
            let options = StreamOptions {
                tools: self.registry.specs(),
                reasoning_effort: self.reasoning_effort,
            };
            // The ContextManager decides what the model sees.
            let request = self.context.lock().unwrap().build(history);
            let mut stream = self.provider.stream(request, options);

            let mut done = None;
            while let Some(event) = stream.next().await {
                match event {
                    StreamEvent::TextDelta(delta) => {
                        on_event(AgentEvent::TextDelta(delta));
                    }
                    StreamEvent::Done { message, usage } => {
                        done = Some((message, usage));
                        break;
                    }
                    StreamEvent::Error(error) => {
                        let error = format!("{error:#}");
                        on_event(AgentEvent::Error(error.clone()));
                        return fail(turn, error);
                    }
                }
            }
            let Some((message, usage)) = done else {
                let error = "Stream ended without producing an assistant message".to_string();
                on_event(AgentEvent::Error(error.clone()));
                return fail(turn, error);
            };

            on_event(AgentEvent::LlmCompleted { turn, usage });
            on_event(AgentEvent::AssistantMessage(message.clone()));
            let calls = message.tool_calls.clone();
            history.push(ChatMessage::Assistant(message));

            if calls.is_empty() {
                self.finish_run(history, start, on_event);
                return RunOutcome {
                    status: RunStatus::Completed,
                    turns: turn + 1,
                    error: None,
                };
            }
            for call in &calls {
                let content = self.execute_call(call, on_event).await;
                history.push(ChatMessage::Tool {
                    tool_call_id: call.id.clone(),
                    content,
                });
            }
        }

        let error = format!("Agent Loop hit the {}-Turn limit", self.max_turns);
        on_event(AgentEvent::Error(error.clone()));
        fail(self.max_turns, error)
    }

    /// The request is the active task; relevant memories ride along with it.
    fn prepare_context(&self, task: &str, on_event: &mut (dyn FnMut(AgentEvent) + Send)) {
        // Sub-agents see only what their parent handed over.
        let recalled: Vec<MemoryContext> = if self.persist {
            self.memory
                .lock()
                .unwrap()
                .retrieve(task, MEMORY_TOP_K)
                .into_iter()
                .map(|m| MemoryContext {
                    content: m.content.clone(),
                    category: m.category.as_str(),
                })
                .collect()
        } else {
            Vec::new()
        };
        let count = recalled.len();
        self.context.lock().unwrap().set_run_context(task, recalled);
        if count > 0 {
            on_event(AgentEvent::Notice(format!(
                "memory · recalled {}",
                plural(count, "memory", "memories")
            )));
        }
    }

    /// After a completed run: compact once the conversation outgrows its
    /// budget, then keep whatever the run said that is worth remembering.
    fn finish_run(
        &self,
        history: &[ChatMessage],
        start: usize,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) {
        let compacted = {
            let mut context = self.context.lock().unwrap();
            if context.needs_compaction(history) {
                context.compact(history)
            } else {
                None
            }
        };
        if let Some(covered) = compacted {
            on_event(AgentEvent::Notice(format!(
                "context compacted · {} summarized",
                plural(covered, "message", "messages")
            )));
        }

        if !self.persist {
            return;
        }
        let start = start.min(history.len());
        let summary = compacted.and_then(|_| self.context.lock().unwrap().summary().cloned());
        let recorded = self.session.lock().unwrap().record(
            self.provider.name(),
            self.provider.model(),
            &history[start..],
            summary.as_ref(),
        );
        if let Err(e) = recorded {
            on_event(AgentEvent::Error(format!("could not save session: {e}")));
        }

        let mut stored = 0;
        let mut memory = self.memory.lock().unwrap();
        for candidate in extract_candidates(&history[start..]) {
            match memory.store(candidate, "session") {
                Ok(StoreResult::Created | StoreResult::Updated) => stored += 1,
                Ok(StoreResult::Rejected(_)) => {}
                Err(e) => on_event(AgentEvent::Error(format!("could not save memory: {e}"))),
            }
        }
        if stored > 0 {
            on_event(AgentEvent::Notice(format!(
                "memory · saved {}",
                plural(stored, "memory", "memories")
            )));
        }
    }

    /// Run one Tool Call through validation, the gate and execution; always
    /// returns the Tool Result text the model will see.
    async fn execute_call(
        &self,
        call: &ToolCallRequest,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> String {
        let (id, name) = (call.id.clone(), call.name.clone());
        on_event(AgentEvent::ToolStart {
            call_id: id.clone(),
            tool_name: name.clone(),
            args_json: call.arguments.clone(),
        });

        let output = match self.authorize(call).await {
            Err(Denial::Invalid(error)) => {
                on_event(AgentEvent::ToolFailed {
                    call_id: id.clone(),
                    tool_name: name.clone(),
                    error: error.clone(),
                });
                error
            }
            Err(Denial::Blocked(reason)) => {
                let output = format!("Error: blocked by security policy — {reason}");
                on_event(AgentEvent::ToolDenied {
                    call_id: id.clone(),
                    tool_name: name.clone(),
                    reason: format!("blocked by security policy: {reason}"),
                });
                output
            }
            Err(Denial::Denied(reason)) => {
                let output = format!("Error: permission denied — {reason}");
                on_event(AgentEvent::ToolDenied {
                    call_id: id.clone(),
                    tool_name: name.clone(),
                    reason,
                });
                output
            }
            Ok(())
                if matches!(
                    call.name.as_str(),
                    crate::subagent::DELEGATE | crate::subagent::ORCHESTRATE
                ) =>
            {
                let args = self
                    .registry
                    .parse(&call.name, &call.arguments)
                    .unwrap_or_default();
                self.run_agent_tool(&call.name, args, on_event).await
            }
            Ok(()) => {
                let ctx = ToolContext {
                    cwd: self.cwd.clone(),
                    security: self.security.clone(),
                };
                let output = self
                    .registry
                    .invoke(&call.name, &call.arguments, &ctx)
                    .await;
                match truncate_chars(&output, MAX_TOOL_RESULT_CHARS) {
                    Some(cut) => {
                        format!("{cut}\n[output truncated at {MAX_TOOL_RESULT_CHARS} chars]")
                    }
                    None => output,
                }
            }
        };
        on_event(AgentEvent::ToolResult {
            call_id: id,
            tool_name: name,
            output: output.clone(),
        });
        output
    }

    async fn authorize(&self, call: &ToolCallRequest) -> Result<(), Denial> {
        let Some(tool) = self.registry.get(&call.name) else {
            return Err(Denial::Invalid(format!(
                "Error: unknown tool \"{}\"",
                call.name
            )));
        };
        let args = self
            .registry
            .parse(&call.name, &call.arguments)
            .map_err(|e| Denial::Invalid(format!("Error: {e}")))?;
        let decision = self
            .security
            .check_tool(&call.name, &call.arguments, &self.cwd);
        if !decision.allowed {
            return Err(Denial::Blocked(decision.reason));
        }
        if !tool.mutating() {
            return Ok(());
        }
        let request = PermissionRequest {
            tool_name: call.name.clone(),
            summary: describe_call(&call.name, &args),
            rule_key: tool.rule_key(&args),
        };
        match self.gate.check(&request).await {
            PermissionDecision::Allowed => Ok(()),
            PermissionDecision::Denied { reason } => Err(Denial::Denied(reason)),
        }
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

enum Denial {
    Invalid(String),
    Blocked(String),
    Denied(String),
}

pub fn describe_call(tool_name: &str, args: &Value) -> String {
    let str_arg = |key: &str| args[key].as_str();
    match (tool_name, str_arg("path"), str_arg("command")) {
        ("write_file", Some(path), _) => {
            format!(
                "write_file {path} ({} bytes)",
                str_arg("content").map_or(0, str::len)
            )
        }
        ("edit_file", Some(path), _) => format!("edit {path}"),
        ("run_bash", _, Some(command)) => format!("run `{command}`"),
        _ => format!("{tool_name} {args}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::default_registry;
    use crate::permissions::{AutoApproveGate, DenyAllGate};
    use crate::security::SecurityMode;
    use crate::session::SessionStore;
    use futures::stream::{self, BoxStream};
    use serde_json::json;
    use std::path::Path;
    use std::sync::Mutex;

    /// Replays one scripted assistant message per call and records requests.
    struct Scripted {
        replies: Mutex<Vec<AssistantMessage>>,
        seen: Mutex<Vec<Vec<ChatMessage>>>,
    }

    impl Scripted {
        fn new(mut replies: Vec<AssistantMessage>) -> Arc<Self> {
            replies.reverse();
            Arc::new(Self {
                replies: Mutex::new(replies),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    impl Provider for Scripted {
        /// A real provider id, so sub-agents inherit this provider.
        fn name(&self) -> &str {
            "openai"
        }
        fn model(&self) -> &str {
            "m"
        }
        fn stream(
            &self,
            messages: Vec<ChatMessage>,
            _: StreamOptions,
        ) -> BoxStream<'static, StreamEvent> {
            self.seen.lock().unwrap().push(messages);
            let events = match self.replies.lock().unwrap().pop() {
                Some(message) => vec![
                    StreamEvent::TextDelta(message.content.clone()),
                    StreamEvent::Done {
                        message,
                        usage: None,
                    },
                ],
                None => vec![StreamEvent::Error(anyhow::anyhow!("no more replies"))],
            };
            stream::iter(events).boxed()
        }
    }

    fn tool_call(id: &str, name: &str, args: Value) -> AssistantMessage {
        AssistantMessage {
            content: String::new(),
            tool_calls: vec![ToolCallRequest {
                id: id.into(),
                name: name.into(),
                arguments: args.to_string(),
                thought_signature: None,
            }],
        }
    }

    fn text(s: &str) -> AssistantMessage {
        AssistantMessage {
            content: s.into(),
            tool_calls: vec![],
        }
    }

    async fn run(
        provider: Arc<Scripted>,
        gate: Arc<dyn PermissionGate>,
        cwd: &std::path::Path,
        max_turns: usize,
    ) -> (RunOutcome, Vec<ChatMessage>, Vec<String>) {
        run_prompt(provider, gate, cwd, max_turns, "go").await
    }

    async fn run_prompt(
        provider: Arc<Scripted>,
        gate: Arc<dyn PermissionGate>,
        cwd: &std::path::Path,
        max_turns: usize,
        prompt: &str,
    ) -> (RunOutcome, Vec<ChatMessage>, Vec<String>) {
        let runtime = Runtime {
            provider,
            registry: Arc::new(parent_registry()),
            gate,
            security: Arc::new(SecurityManager::new(SecurityPolicy::default_for(
                Path::new(cwd),
                SecurityMode::Workspace,
            ))),
            context: Arc::new(Mutex::new(ContextManager::default())),
            memory: Arc::new(Mutex::new(MemoryManager::load(cwd))),
            session: Arc::new(Mutex::new(SessionLog::fresh(SessionStore::new(
                cwd.join("sessions"),
            )))),
            skills: Arc::new(SkillRegistry::load(cwd)),
            cwd: cwd.into(),
            max_turns,
            reasoning_effort: None,
            persist: true,
            obs: Arc::default(),
            execution: "main".into(),
        };
        let mut history = vec![ChatMessage::user(prompt)];
        let mut events = Vec::new();
        let outcome = runtime
            .run(&mut history, &mut |e| events.push(format!("{e:?}")))
            .await;
        (outcome, history, events)
    }

    #[tokio::test]
    async fn runs_tools_then_completes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let provider = Scripted::new(vec![
            tool_call("c1", "read_file", json!({"path": "a.txt"})),
            text("done"),
        ]);

        let (outcome, history, _) = run(
            provider.clone(),
            Arc::new(DenyAllGate),
            dir.path(),
            MAX_TURNS,
        )
        .await;

        assert_eq!(outcome.status, RunStatus::Completed);
        assert_eq!(outcome.turns, 2);
        assert_eq!(history.len(), 4);
        let ChatMessage::Tool { content, .. } = &history[2] else {
            panic!("expected tool result")
        };
        assert!(
            content.starts_with("hello"),
            "read_file is not mutating so the deny gate never ran"
        );
        // Second request: active task, then the turn with its tool result.
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen[1].len(), 4);
        assert_eq!(seen[1][0].content(), "## Active task\ngo");
    }

    #[tokio::test]
    async fn delegation_runs_a_child_and_returns_only_its_result() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let provider = Scripted::new(vec![
            tool_call(
                "p1",
                "delegate_to_agent",
                json!({"task": "what is in a.txt", "role": "researcher", "constraints": ["be brief"]}),
            ),
            tool_call("c1", "read_file", json!({"path": "a.txt"})),
            text("Remember that a.txt says hello"),
            text("done"),
        ]);
        let (outcome, history, events) = run(
            provider.clone(),
            Arc::new(DenyAllGate),
            dir.path(),
            MAX_TURNS,
        )
        .await;

        assert_eq!(outcome.status, RunStatus::Completed);
        assert_eq!(history.len(), 4, "the child's transcript stays out");
        let result = history[2].content();
        assert!(
            result
                .starts_with("sub-agent completed\nrole: researcher\nmodel: openai / m\nturns: 2"),
            "{result}"
        );
        assert!(
            result.contains("Remember that a.txt says hello")
                && result.contains("tools used: read_file")
        );

        let seen = provider.seen.lock().unwrap();
        let child_first = &seen[1];
        assert!(
            child_first[0]
                .content()
                .starts_with("You are a research sub-agent")
        );
        assert!(child_first.iter().any(|m| {
            m.content()
                .ends_with("what is in a.txt\n\nConstraints:\n- be brief")
        }));
        assert!(
            child_first.iter().all(|m| m.content() != "go"),
            "no parent conversation"
        );
        assert!(
            events
                .iter()
                .any(|e| e.contains("agent · researcher → read_file")),
            "{events:?}"
        );
        assert!(
            !events.iter().any(|e| e.contains("memory · saved")),
            "children never write memory"
        );
    }

    #[tokio::test]
    async fn orchestration_hands_results_to_dependents_and_skips_broken_ones() {
        let dir = tempfile::tempdir().unwrap();
        let plan = json!({"maxConcurrency": 1, "tasks": [
            {"id": "a", "task": "find it", "role": "researcher"},
            {"id": "b", "task": "use it", "dependencies": ["a"], "role": "planner"},
            {"id": "x", "task": "bad", "role": "nope"},
            {"id": "y", "task": "after bad", "dependencies": ["x"]},
        ]});
        let provider = Scripted::new(vec![
            tool_call("p1", "orchestrate_tasks", plan),
            text("A found"),
            text("B planned"),
            text("done"),
        ]);
        let (_, history, _) = run(
            provider.clone(),
            Arc::new(DenyAllGate),
            dir.path(),
            MAX_TURNS,
        )
        .await;
        let digest = history[2].content();
        assert!(
            digest.starts_with(
                "orchestration partial — 2 completed, 1 failed, 1 skipped, 0 cancelled (of 4)"
            ),
            "{digest}"
        );
        assert!(
            digest.contains("a: completed\n  A found")
                && digest.contains("x: failed\n  unknown role \"nope\"")
        );
        assert!(digest.contains("y: skipped"));
        {
            let seen = provider.seen.lock().unwrap();
            assert!(
                seen[2]
                    .iter()
                    .any(|m| m.content().contains("Context:\n## a (completed)\nA found")),
                "b sees a's result"
            );
        }

        let rejected = Scripted::new(vec![
            tool_call(
                "p1",
                "orchestrate_tasks",
                json!({"tasks": [{"id": "a", "task": "t", "dependencies": ["a"]}]}),
            ),
            text("ok"),
        ]);
        let (_, history, _) = run(rejected, Arc::new(DenyAllGate), dir.path(), MAX_TURNS).await;
        assert!(
            history[2]
                .content()
                .starts_with("plan rejected: task \"a\" depends on itself"),
            "{}",
            history[2].content()
        );
    }

    #[tokio::test]
    async fn a_child_never_gets_the_agent_tools() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(vec![
            tool_call(
                "p1",
                "delegate_to_agent",
                json!({"task": "t", "tools": ["delegate_to_agent"]}),
            ),
            text("ok"),
        ]);
        let (_, history, _) = run(provider, Arc::new(DenyAllGate), dir.path(), MAX_TURNS).await;
        assert!(
            history[2].content().contains("- no usable tools for role \"general\" — delegate_to_agent is not available to sub-agents"),
            "{}",
            history[2].content()
        );
    }

    #[tokio::test]
    async fn a_slash_skill_becomes_context_and_only_the_rest_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("skills/g")).unwrap();
        std::fs::write(
            dir.path().join("skills/g/SKILL.md"),
            "---\nname: grill\ndescription: d\n---\nAsk hard questions.",
        )
        .unwrap();
        let provider = Scripted::new(vec![text("ok")]);
        let (_, history, events) = run_prompt(
            provider.clone(),
            Arc::new(DenyAllGate),
            dir.path(),
            MAX_TURNS,
            "/grill my plan",
        )
        .await;
        assert_eq!(history[0].content(), "my plan");
        assert!(
            events.contains(&r#"Notice("skill · grill activated")"#.to_string()),
            "{events:?}"
        );
        let seen = provider.seen.lock().unwrap();
        assert!(
            seen[0]
                .iter()
                .any(|m| m.content() == "## Skill: grill\n\nAsk hard questions.")
        );
    }

    #[tokio::test]
    async fn remembers_across_runs_and_recalls_for_a_related_task() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(vec![text("noted"), text("fridays")]);
        let runtime = Runtime {
            provider: provider.clone(),
            registry: Arc::new(default_registry()),
            gate: Arc::new(DenyAllGate),
            security: Arc::new(SecurityManager::new(SecurityPolicy::default_for(
                dir.path(),
                SecurityMode::Workspace,
            ))),
            context: Default::default(),
            memory: Arc::new(Mutex::new(MemoryManager::load(dir.path()))),
            session: Arc::new(Mutex::new(SessionLog::fresh(SessionStore::new(
                dir.path().join("sessions"),
            )))),
            skills: Arc::new(SkillRegistry::load(dir.path())),
            cwd: dir.path().into(),
            max_turns: MAX_TURNS,
            reasoning_effort: None,
            persist: true,
            obs: Arc::default(),
            execution: "main".into(),
        };
        let mut history = vec![ChatMessage::user("Remember that deploys happen on Fridays")];
        let mut events = Vec::new();
        runtime
            .run(&mut history, &mut |e| events.push(format!("{e:?}")))
            .await;
        assert!(
            events.contains(&r#"Notice("memory · saved 1 memory")"#.to_string()),
            "{events:?}"
        );

        // A fresh manager sees it on disk, as the next app start would.
        *runtime.memory.lock().unwrap() = MemoryManager::load(dir.path());
        history.push(ChatMessage::user("when do deploys happen"));
        events.clear();
        runtime
            .run(&mut history, &mut |e| events.push(format!("{e:?}")))
            .await;
        assert!(
            events.contains(&r#"Notice("memory · recalled 1 memory")"#.to_string()),
            "{events:?}"
        );
        let seen = provider.seen.lock().unwrap();
        let request: Vec<&str> = seen[1].iter().map(ChatMessage::content).collect();
        assert_eq!(
            request[1],
            "- (fact) Remember that deploys happen on Fridays"
        );

        // Both completed runs were recorded, in order, under one session.
        let log = runtime.session.lock().unwrap();
        let saved = log.store().load(log.id()).unwrap();
        let texts: Vec<&str> = saved.messages.iter().map(ChatMessage::content).collect();
        assert_eq!(
            texts,
            history.iter().map(ChatMessage::content).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn security_policy_wins_over_an_approving_gate() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(vec![
            tool_call("c1", "run_bash", json!({"command": "echo hi && rm -rf /"})),
            tool_call(
                "c2",
                "write_file",
                json!({"path": "../escape.txt", "content": "x"}),
            ),
            text("ok"),
        ]);

        let (outcome, history, events) =
            run(provider, Arc::new(AutoApproveGate), dir.path(), MAX_TURNS).await;

        assert_eq!(outcome.status, RunStatus::Completed);
        for i in [2, 4] {
            let ChatMessage::Tool { content, .. } = &history[i] else {
                panic!("expected tool result")
            };
            assert!(
                content.starts_with("Error: blocked by security policy"),
                "{content}"
            );
        }
        assert!(!dir.path().parent().unwrap().join("escape.txt").exists());
        assert_eq!(
            events
                .iter()
                .filter(|e| e.starts_with("ToolDenied"))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn bash_gets_a_filtered_environment() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(vec![
            tool_call("c1", "run_bash", json!({"command": "env"})),
            text("ok"),
        ]);

        let (_, history, _) = run(provider, Arc::new(AutoApproveGate), dir.path(), MAX_TURNS).await;

        let ChatMessage::Tool { content, .. } = &history[2] else {
            panic!("expected tool result")
        };
        assert!(content.contains("PATH="), "{content}");
        assert!(content.contains("NO_COLOR=1"));
        for line in content.lines().filter(|l| l.contains('=')) {
            let name = line.split('=').next().unwrap();
            assert!(
                !name.ends_with("_API_KEY") && !name.starts_with("OPENAI_"),
                "{line}"
            );
        }
    }

    #[tokio::test]
    async fn denied_mutating_call_reports_back_to_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(vec![
            tool_call("c1", "write_file", json!({"path": "x.txt", "content": "x"})),
            text("ok"),
        ]);

        let (outcome, history, events) = run(
            provider.clone(),
            Arc::new(DenyAllGate),
            dir.path(),
            MAX_TURNS,
        )
        .await;

        assert_eq!(outcome.status, RunStatus::Completed);
        assert!(!dir.path().join("x.txt").exists());
        let ChatMessage::Tool { content, .. } = &history[2] else {
            panic!()
        };
        assert_eq!(
            content,
            "Error: permission denied — permission denied for write_file"
        );
        assert!(events.iter().any(|e| e.starts_with("ToolDenied")));
    }

    #[tokio::test]
    async fn approved_mutating_call_runs() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(vec![
            tool_call("c1", "write_file", json!({"path": "x.txt", "content": "x"})),
            text("ok"),
        ]);
        let (outcome, _, _) = run(
            provider.clone(),
            Arc::new(AutoApproveGate),
            dir.path(),
            MAX_TURNS,
        )
        .await;
        assert_eq!(outcome.status, RunStatus::Completed);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("x.txt")).unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn invalid_and_unknown_calls_become_errors_not_crashes() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(vec![
            tool_call("c1", "nope", json!({})),
            tool_call("c2", "read_file", json!({})),
            text("ok"),
        ]);
        let (outcome, history, _) = run(
            provider.clone(),
            Arc::new(AutoApproveGate),
            dir.path(),
            MAX_TURNS,
        )
        .await;
        assert_eq!(outcome.status, RunStatus::Completed);
        let results: Vec<_> = history
            .iter()
            .filter_map(|m| match m {
                ChatMessage::Tool { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(results[0], "Error: unknown tool \"nope\"");
        assert!(
            results[1].starts_with("Error: invalid arguments"),
            "{}",
            results[1]
        );
    }

    #[tokio::test]
    async fn stops_at_the_turn_limit() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(vec![
            tool_call("c1", "glob", json!({"pattern": "*"})),
            tool_call("c2", "glob", json!({"pattern": "*"})),
        ]);
        let (outcome, _, _) = run(provider.clone(), Arc::new(AutoApproveGate), dir.path(), 2).await;
        assert_eq!(outcome.status, RunStatus::Failed);
        assert_eq!(
            outcome.error.as_deref(),
            Some("Agent Loop hit the 2-Turn limit")
        );
    }

    #[tokio::test]
    async fn provider_errors_fail_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Scripted::new(vec![]);
        let (outcome, history, _) = run(
            provider.clone(),
            Arc::new(AutoApproveGate),
            dir.path(),
            MAX_TURNS,
        )
        .await;
        assert_eq!(outcome.status, RunStatus::Failed);
        assert_eq!(outcome.error.as_deref(), Some("no more replies"));
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn describes_calls_for_the_permission_prompt() {
        assert_eq!(
            describe_call("write_file", &json!({"path": "a", "content": "abc"})),
            "write_file a (3 bytes)"
        );
        assert_eq!(describe_call("edit_file", &json!({"path": "a"})), "edit a");
        assert_eq!(
            describe_call("run_bash", &json!({"command": "ls"})),
            "run `ls`"
        );
        assert_eq!(describe_call("x", &json!({"k": 1})), r#"x {"k":1}"#);
    }
}
