//! The Permission Gate runs before a mutating Tool Call executes.

use std::collections::BTreeSet;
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
pub struct AskUserGate<A: Asker> {
    asker: A,
    allowed: Mutex<BTreeSet<String>>,
}

impl<A: Asker> AskUserGate<A> {
    pub fn new(asker: A) -> Self {
        Self {
            asker,
            allowed: Mutex::new(BTreeSet::new()),
        }
    }
}

#[async_trait]
impl<A: Asker> PermissionGate for AskUserGate<A> {
    async fn check(&self, request: &PermissionRequest) -> PermissionDecision {
        if let Some(key) = &request.rule_key
            && self.allowed.lock().unwrap().contains(key)
        {
            return PermissionDecision::Allowed;
        }
        match self.asker.ask(request).await {
            Some(PermissionResponse::Once) => PermissionDecision::Allowed,
            Some(PermissionResponse::Always) => {
                if let Some(key) = &request.rule_key {
                    self.allowed.lock().unwrap().insert(key.clone());
                }
                PermissionDecision::Allowed
            }
            Some(PermissionResponse::Deny) | None => PermissionDecision::Denied {
                reason: "the user declined".into(),
            },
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
}
