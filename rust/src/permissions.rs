//! The Permission Gate runs before a mutating Tool Call executes.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;

#[derive(Debug, Clone)]
pub struct PermissionRequest {
    pub tool_name: String,
    /// Human/LLM-readable summary of the requested action.
    pub summary: String,
    /// Session-allowlist identity; requests sharing it can be approved once
    /// with "always".
    pub rule_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PermissionDecision {
    Allowed,
    Denied { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PermissionResponse {
    Once,
    Always,
    Deny,
}

#[async_trait]
pub trait PermissionGate: Send + Sync {
    async fn check(&self, request: &PermissionRequest) -> PermissionDecision;
}

/// Approves everything: `--yolo` and tests.
pub struct AutoApproveGate;

#[async_trait]
impl PermissionGate for AutoApproveGate {
    async fn check(&self, _: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::Allowed
    }
}

/// Denies everything.
#[cfg(test)]
pub struct DenyAllGate;

#[cfg(test)]
#[async_trait]
impl PermissionGate for DenyAllGate {
    async fn check(&self, request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::Denied {
            reason: format!("permission denied for {}", request.tool_name),
        }
    }
}

/// Something that can put a request in front of the user and get an answer.
#[async_trait]
pub trait Asker: Send + Sync {
    /// `None` means nobody could answer (e.g. stdin closed): deny.
    async fn ask(&self, request: &PermissionRequest) -> Option<PermissionResponse>;
}

/// Asks the user and remembers "always" answers for the rest of the session.
/// Approvals are keyed by tool *and* rule key, so allowing `npm` for
/// `run_bash` does not allow anything for another tool.
pub struct AskUserGate<A: Asker> {
    asker: A,
    /// `tool:ruleKey` -> display label.
    allowed: Mutex<BTreeMap<String, String>>,
}

impl<A: Asker> AskUserGate<A> {
    pub fn new(asker: A) -> Self {
        Self {
            asker,
            allowed: Mutex::new(BTreeMap::new()),
        }
    }

    /// Human-readable rules granted with "always" this session, e.g. "npm".
    pub fn allowed_rules(&self) -> Vec<String> {
        self.allowed.lock().unwrap().values().cloned().collect()
    }
}

fn allow_key(request: &PermissionRequest, rule_key: &str) -> String {
    format!("{}:{rule_key}", request.tool_name)
}

#[async_trait]
impl<A: Asker> PermissionGate for AskUserGate<A> {
    async fn check(&self, request: &PermissionRequest) -> PermissionDecision {
        if let Some(rule) = &request.rule_key
            && self
                .allowed
                .lock()
                .unwrap()
                .contains_key(&allow_key(request, rule))
        {
            return PermissionDecision::Allowed;
        }
        match self.asker.ask(request).await {
            Some(PermissionResponse::Once) => PermissionDecision::Allowed,
            Some(PermissionResponse::Always) => {
                if let Some(rule) = &request.rule_key {
                    let label = if rule == "(project root)" {
                        format!("{} at project root", request.tool_name)
                    } else {
                        rule.clone()
                    };
                    self.allowed
                        .lock()
                        .unwrap()
                        .insert(allow_key(request, rule), label);
                }
                PermissionDecision::Allowed
            }
            Some(PermissionResponse::Deny) | None => PermissionDecision::Denied {
                reason: "the user declined".into(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    /// Approve every tool call.
    Auto,
    /// Ask before mutating tools.
    Manual,
    /// Refuse mutations; the agent proposes a plan instead.
    Plan,
}

impl PermissionMode {
    /// shift+tab cycle order: auto -> manual -> plan -> auto.
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Manual,
            Self::Manual => Self::Plan,
            Self::Plan => Self::Auto,
        }
    }
}

/// A gate whose behaviour is switchable at runtime (shift+tab).
pub struct ModeGate<A: Asker> {
    mode: Mutex<PermissionMode>,
    ask: AskUserGate<A>,
}

impl<A: Asker> ModeGate<A> {
    pub fn new(mode: PermissionMode, asker: A) -> Self {
        Self {
            mode: Mutex::new(mode),
            ask: AskUserGate::new(asker),
        }
    }

    pub fn set_mode(&self, mode: PermissionMode) {
        *self.mode.lock().unwrap() = mode;
    }

    pub fn allowed_rules(&self) -> Vec<String> {
        self.ask.allowed_rules()
    }
}

#[async_trait]
impl<A: Asker> PermissionGate for ModeGate<A> {
    async fn check(&self, request: &PermissionRequest) -> PermissionDecision {
        let mode = *self.mode.lock().unwrap();
        match mode {
            PermissionMode::Auto => PermissionDecision::Allowed,
            PermissionMode::Plan => PermissionDecision::Denied {
                reason: "plan mode is on: do not run mutating tools. Describe the plan and wait for the user to switch modes.".into(),
            },
            PermissionMode::Manual => self.ask.check(request).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Scripted(Vec<PermissionResponse>, AtomicUsize);

    #[async_trait]
    impl Asker for Scripted {
        async fn ask(&self, _: &PermissionRequest) -> Option<PermissionResponse> {
            self.0.get(self.1.fetch_add(1, Ordering::SeqCst)).copied()
        }
    }

    fn req(key: Option<&str>) -> PermissionRequest {
        PermissionRequest {
            tool_name: "run_bash".into(),
            summary: "run `npm test`".into(),
            rule_key: key.map(Into::into),
        }
    }

    #[tokio::test]
    async fn always_allowlists_the_rule_key_for_the_session() {
        let gate = AskUserGate::new(Scripted(
            vec![PermissionResponse::Always],
            AtomicUsize::new(0),
        ));
        assert_eq!(
            gate.check(&req(Some("npm"))).await,
            PermissionDecision::Allowed
        );
        // Second call is not asked (the script has no more answers).
        assert_eq!(
            gate.check(&req(Some("npm"))).await,
            PermissionDecision::Allowed
        );
        // A different key is asked again; no answer means deny.
        assert!(matches!(
            gate.check(&req(Some("rm"))).await,
            PermissionDecision::Denied { .. }
        ));
    }

    #[tokio::test]
    async fn once_and_deny_do_not_persist() {
        let gate = AskUserGate::new(Scripted(
            vec![PermissionResponse::Once, PermissionResponse::Deny],
            AtomicUsize::new(0),
        ));
        assert_eq!(
            gate.check(&req(Some("npm"))).await,
            PermissionDecision::Allowed
        );
        assert_eq!(
            gate.check(&req(Some("npm"))).await,
            PermissionDecision::Denied {
                reason: "the user declined".into()
            }
        );
    }

    #[tokio::test]
    async fn fixed_gates() {
        assert_eq!(
            AutoApproveGate.check(&req(None)).await,
            PermissionDecision::Allowed
        );
        assert_eq!(
            DenyAllGate.check(&req(None)).await,
            PermissionDecision::Denied {
                reason: "permission denied for run_bash".into()
            }
        );
    }

    #[tokio::test]
    async fn allowlist_keys_are_per_tool_and_label_the_project_root() {
        let gate = AskUserGate::new(Scripted(
            vec![PermissionResponse::Always],
            AtomicUsize::new(0),
        ));
        let mut write = req(Some("(project root)"));
        write.tool_name = "write_file".into();
        assert_eq!(gate.check(&write).await, PermissionDecision::Allowed);
        assert_eq!(gate.allowed_rules(), vec!["write_file at project root"]);
        let mut edit = write.clone();
        edit.tool_name = "edit_file".into();
        // Same rule key, different tool: asked again (and the script is empty).
        assert!(matches!(
            gate.check(&edit).await,
            PermissionDecision::Denied { .. }
        ));
    }

    #[tokio::test]
    async fn requests_without_a_rule_key_are_never_allowlisted() {
        let gate = AskUserGate::new(Scripted(
            vec![PermissionResponse::Always],
            AtomicUsize::new(0),
        ));
        assert_eq!(gate.check(&req(None)).await, PermissionDecision::Allowed);
        assert!(gate.allowed_rules().is_empty());
        assert!(matches!(
            gate.check(&req(None)).await,
            PermissionDecision::Denied { .. }
        ));
    }

    #[test]
    fn modes_cycle_auto_manual_plan() {
        assert_eq!(PermissionMode::Auto.next(), PermissionMode::Manual);
        assert_eq!(PermissionMode::Manual.next(), PermissionMode::Plan);
        assert_eq!(PermissionMode::Plan.next(), PermissionMode::Auto);
    }

    #[tokio::test]
    async fn mode_gate_switches_behaviour_live() {
        let gate = ModeGate::new(
            PermissionMode::Auto,
            Scripted(vec![PermissionResponse::Always], AtomicUsize::new(0)),
        );
        assert_eq!(
            gate.check(&req(Some("npm"))).await,
            PermissionDecision::Allowed
        );
        assert!(gate.allowed_rules().is_empty(), "auto mode never asks");

        gate.set_mode(PermissionMode::Plan);
        let PermissionDecision::Denied { reason } = gate.check(&req(Some("npm"))).await else {
            panic!("plan mode must deny");
        };
        assert!(reason.starts_with("plan mode is on"));

        gate.set_mode(PermissionMode::Manual);
        assert_eq!(
            gate.check(&req(Some("npm"))).await,
            PermissionDecision::Allowed
        );
        assert_eq!(gate.allowed_rules(), vec!["npm"]);
    }
}
