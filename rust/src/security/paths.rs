//! Workspace boundary: normalize → resolve → check containment → resolve
//! symlinks → check containment again → sensitive-file policy.
//!
//! Containment compares path components, never string prefixes: a prefix
//! check wrongly accepts `/project-secret` when the root is `/project`.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::{Capability, Decision, FilesystemPolicy, RiskLevel};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathOperation {
    Read,
    Write,
}

/// Encoded traversal that a naive resolver would miss.
static ENCODED_TRAVERSAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)%2e|%2f|%5c|%252e").unwrap());

/// Files that are never ordinary source, whatever the mode.
static SENSITIVE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)(^|/)\.env(\.|$)",
        r"(?i)(^|/)\.env\..*$",
        r"(?i)\.(pem|key|p12|pfx|jks|keystore)$",
        r"(?i)(^|/)id_(rsa|dsa|ecdsa|ed25519)(\.pub)?$",
        r"(?i)(^|/)(credentials|service-?account|serviceAccountKey)[^/]*\.json$",
        r"(?i)(^|/)secrets?\.[^/]*$",
        r"(?i)(^|/)\.npmrc$",
        r"(?i)(^|/)\.netrc$",
        r"(?i)(^|/)\.htpasswd$",
        r"(?i)(^|/)\.aws/credentials$",
        r"(?i)(^|/)\.ssh/",
        r"(?i)(^|/)\.docker/config\.json$",
    ]
    .iter()
    .map(|p| Regex::new(p).unwrap())
    .collect()
});

static GIT_INTERNAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(^|/)\.git(/|$)").unwrap());

pub fn is_sensitive_path(target: &Path) -> bool {
    let normalized = target.to_string_lossy();
    SENSITIVE.iter().any(|p| p.is_match(&normalized))
}

/// `base.join(requested)` with `.` and `..` folded lexically, like Node's
/// `path.resolve`. Symlinks are handled separately.
pub fn resolve(base: &Path, requested: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in base.join(requested).components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// True when `target` is `root` or lives beneath it.
pub fn is_path_inside(root: &Path, target: &Path) -> bool {
    resolve(Path::new("/"), target).starts_with(resolve(Path::new("/"), root))
}

/// Resolve symlinks; for a path that does not exist yet (a write target),
/// resolve the nearest existing ancestor and re-attach the rest.
pub fn realpath_or_parent(target: &Path) -> Option<PathBuf> {
    let mut existing = target;
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            return Some(
                rest.iter()
                    .rev()
                    .fold(real, |acc: PathBuf, part| acc.join(part)),
            );
        }
        rest.push(existing.file_name()?);
        existing = existing.parent()?;
    }
}

pub struct PathCheck<'a> {
    pub workspace_root: &'a Path,
    pub real_root: &'a Path,
    pub requested: &'a str,
    pub cwd: &'a Path,
    pub operation: PathOperation,
    pub policy: &'a FilesystemPolicy,
    pub capabilities: &'a BTreeSet<Capability>,
}

pub fn check_path_access(c: &PathCheck) -> Decision {
    if c.requested.trim().is_empty() {
        return Decision::deny("empty path", RiskLevel::High);
    }
    if c.requested.contains('\0') {
        return Decision::deny("path contains a null byte", RiskLevel::Critical);
    }
    if ENCODED_TRAVERSAL.is_match(c.requested) {
        return Decision::deny(
            "path contains encoded traversal sequences",
            RiskLevel::Critical,
        );
    }

    let resolved = resolve(c.cwd, Path::new(c.requested));

    if let Some(denied) = c
        .policy
        .denied_paths
        .iter()
        .find(|d| is_path_inside(d, &resolved))
    {
        return Decision::deny(
            format!("path is inside denied location \"{}\"", denied.display()),
            RiskLevel::Critical,
        );
    }

    let extra: Vec<&PathBuf> = match c.operation {
        PathOperation::Read => c.policy.allowed_read_paths.iter().collect(),
        PathOperation::Write => c
            .policy
            .allowed_write_paths
            .iter()
            .chain(&c.policy.allowed_read_paths)
            .collect(),
    };
    let in_workspace =
        |p: &Path| is_path_inside(c.workspace_root, p) || is_path_inside(c.real_root, p);
    let in_extra = |p: &Path| extra.iter().any(|root| is_path_inside(root, p));

    if !in_workspace(&resolved) && !in_extra(&resolved) {
        return Decision::deny(
            "path resolves outside the configured workspace",
            RiskLevel::Critical,
        );
    }

    // Symlink escape: resolve and re-check. A link that stays inside is fine.
    if let Some(real) = realpath_or_parent(&resolved)
        && real != resolved
        && !in_workspace(&real)
    {
        if !in_extra(&real) {
            return Decision::deny(
                "symlink or junction resolves outside the workspace",
                RiskLevel::Critical,
            );
        }
        // Leaving the workspace for an explicitly allowed location is opt-in.
        if !c.policy.allow_symlinks {
            return Decision::deny(
                "symlink or junction leaving the workspace is not permitted",
                RiskLevel::High,
            );
        }
    }

    if is_sensitive_path(&resolved) {
        return match c.operation {
            PathOperation::Read => Decision::deny(
                "sensitive file: reading credentials and secret files is denied by default",
                RiskLevel::High,
            ),
            PathOperation::Write => Decision::deny(
                "sensitive file: refusing to write or modify secret material",
                RiskLevel::Critical,
            ),
        };
    }

    // .git is readable (git commands need it) but not writable through tools.
    if c.operation == PathOperation::Write && GIT_INTERNAL.is_match(&resolved.to_string_lossy()) {
        return Decision::deny(
            "refusing to modify .git internals directly — use git commands",
            RiskLevel::High,
        );
    }

    let (capability, risk, verb) = match c.operation {
        PathOperation::Read => (Capability::FilesystemRead, RiskLevel::Low, "read"),
        PathOperation::Write => (Capability::FilesystemWrite, RiskLevel::Medium, "write"),
    };
    if !c.capabilities.contains(&capability) {
        return Decision::missing(capability);
    }
    Decision::allow(format!("allowed: {verb} inside workspace"), risk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment_uses_components_not_prefixes() {
        assert!(!is_path_inside(
            Path::new("/project"),
            Path::new("/project-secret")
        ));
        assert!(is_path_inside(
            Path::new("/project"),
            Path::new("/project/src")
        ));
        assert!(is_path_inside(Path::new("/project"), Path::new("/project")));
        assert!(!is_path_inside(
            Path::new("/project"),
            Path::new("/project/../etc")
        ));
    }

    #[test]
    fn resolve_folds_dot_segments() {
        assert_eq!(
            resolve(Path::new("/w"), Path::new("a/../../x")),
            PathBuf::from("/x")
        );
        assert_eq!(
            resolve(Path::new("/w"), Path::new("./a/./b")),
            PathBuf::from("/w/a/b")
        );
        assert_eq!(
            resolve(Path::new("/w"), Path::new("/abs")),
            PathBuf::from("/abs")
        );
        assert_eq!(
            resolve(Path::new("/"), Path::new("../../..")),
            PathBuf::from("/")
        );
    }

    #[test]
    fn recognises_secret_shaped_paths() {
        for target in [
            ".env",
            ".env.local",
            "config/id_rsa",
            "keys/service-account.json",
            "tls/server.pem",
            "secrets.yaml",
            "/h/.ssh/config",
        ] {
            assert!(is_sensitive_path(Path::new(target)), "{target}");
        }
        assert!(!is_sensitive_path(Path::new("src/index.ts")));
        assert!(!is_sensitive_path(Path::new("src/environment.ts")));
    }
}
