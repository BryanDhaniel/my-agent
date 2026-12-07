//! Shell command security. The whole command is analyzed, not just its first
//! token: `echo ok && rm -rf /` must not inherit `echo`'s safety. Every
//! segment is classified and the verdict is the worst one.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::paths::{is_path_inside, resolve};
use super::{Capability, CommandPolicy, Decision, RiskLevel, SecurityMode};

/// Ordered by severity so `max` picks the worst segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommandClass {
    Safe,
    Caution,
    Dangerous,
    Forbidden,
}

fn compile(patterns: &[&str]) -> Vec<Regex> {
    patterns.iter().map(|p| Regex::new(p).unwrap()).collect()
}

static FORBIDDEN: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    compile(&[
        r"(?i)\brm\s+(-[a-zA-Z]*\s+)*(-rf?|--recursive|--force).*(/\s*$|/$)",
        r"(?i)\brm\s+-[a-zA-Z]*r[a-zA-Z]*\s+(/|\*|~)(\s|$)",
        r"(?i)\b(mkfs|format|diskpart)\b",
        r"(?i)\bdd\s+if=",
        r"(?i)\b(shutdown|reboot|halt|poweroff)\b",
        r":\s*\(\s*\)\s*\{",
        r"(?i)\breg\s+delete\b",
        r"(?i)\bnet\s+user\b",
        r"(?i)\bInvoke-Expression\b|\biex\b",
        r"(?i)\b(curl|wget)\b[^\n]*\|\s*(ba|z|k)?sh\b",
        r"(?i)\bchmod\s+(-R\s+)?777\s+/",
        r"(?i)\bdel\s+/[a-z]*\s*/[a-z]*s",
        r"(?i)\bRemove-Item\b[^\n]*-Recurse[^\n]*(C:\\|^/)",
        r"(?i)\b(vssadmin\s+delete\s+shadows|wmic\s+process\s+call\s+create)\b",
        r"(?i)\bgit\s+push\b[^\n]*--force",
    ])
});

static DANGEROUS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    compile(&[
        r"(?i)^(\s*)(rm|rmdir|del|rd|erase|shred|truncate)\b",
        r"(?i)\b(kill|killall|taskkill|Stop-Process)\b",
        r"(?i)\b(chmod|chown|attrib|takeown|icacls|sudo|su)\b",
        r"(?i)\bgit\s+(clean\s+-fd?|reset\s+--hard)\b",
        // Any recursive delete is destructive, even inside the workspace.
        r"(?i)\bRemove-Item\b[^\n]*-Recurse",
    ])
});

static CAUTION: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    compile(&[
        r"(?i)\b(npm|pnpm|yarn)\s+(install|ci|add|update|remove)\b",
        r"(?i)\bpip\s+install\b",
        r"(?i)\b(cargo|go|dotnet|make)\s+build\b",
        r"(?i)\bdocker\s+(build|run|pull|push)\b",
        r"(?i)\bgit\s+(checkout|reset|commit|push|merge|rebase|restore)\b",
        r"(?i)\bnpm\s+(install|publish)\b",
    ])
});

static SAFE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    compile(&[
        r"(?i)\bgit\s+(status|diff|log|show|branch|rev-parse|remote\s+-v)\b",
        r"(?i)^(ls|dir|pwd|cd|cat|type|echo|head|tail|wc|sort|uniq|which|where)\b",
        r"(?i)\bgrep\b",
        r"(?i)\bfind\b",
        r"(?i)\b(npm|pnpm|yarn)\s+(test|run)\b",
        r"(?i)\btsc(\s+--noEmit)?\b",
        r"(?i)\bnode\s+(-v|--version)\b",
        r"(?i)\bvitest\b",
    ])
});

/// Commands that reach the network. Package managers are deliberately absent:
/// installing dependencies is ordinary work in workspace mode.
static NETWORKY: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    compile(&[
        r"(?i)\b(curl|wget|ssh|scp|rsync|nc|telnet)\b",
        r"(?i)\bdocker\s+(pull|push)\b",
        r"(?i)\bgit\s+(clone|fetch|pull|push)\b",
    ])
});

static CHAIN_TOKENS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(;|&&|\|\||\||>>|>|<|&|\n|\r)").unwrap());
static SUBSTITUTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\$\(|`|\$\{)").unwrap());
static DOLLAR_PAREN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\(([^)]*)\)").unwrap());
static BACKTICK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`]*)`").unwrap());
static DOLLAR_BRACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([^}]*)\}").unwrap());
static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r";|&&|\|\||\||\n|\r").unwrap());
static ENV_ASSIGNMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap());

#[derive(Debug)]
pub struct CommandAnalysis {
    pub classification: CommandClass,
    pub executables: Vec<String>,
    pub uses_network: bool,
    pub reason: &'static str,
}

/// Split a command into independently classifiable segments; substitutions
/// become segments of their own.
pub fn split_segments(command: &str) -> Vec<String> {
    let s = DOLLAR_PAREN.replace_all(command, " ; $1 ; ");
    let s = BACKTICK.replace_all(&s, " ; $1 ; ");
    let s = DOLLAR_BRACE.replace_all(&s, " ; $1 ; ");
    SEPARATORS
        .split(&s)
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .map(String::from)
        .collect()
}

/// Best-effort executable name for a segment (skips `VAR=value` prefixes).
pub fn executable_of(segment: &str) -> String {
    let without_redirect = segment.split(['<', '>']).next().unwrap_or("").trim();
    without_redirect
        .split_whitespace()
        .find(|t| !ENV_ASSIGNMENT.is_match(t))
        .map(|t| {
            let t = t.trim_matches(|c| c == '"' || c == '\'');
            t.rsplit(['/', '\\']).next().unwrap_or(t).to_lowercase()
        })
        .unwrap_or_default()
}

fn classify_segment(segment: &str) -> CommandClass {
    let any = |set: &[Regex]| set.iter().any(|p| p.is_match(segment));
    if any(&FORBIDDEN) {
        CommandClass::Forbidden
    } else if !executable_of(segment).is_empty() && any(&DANGEROUS) {
        CommandClass::Dangerous
    } else if any(&CAUTION) {
        CommandClass::Caution
    } else if any(&SAFE) {
        CommandClass::Safe
    } else {
        CommandClass::Caution // unknown: fail closed
    }
}

/// A `<` or `>` with something after it (a trailing `>` alone is not a redirect).
fn has_redirect(command: &str) -> bool {
    command
        .char_indices()
        .any(|(i, c)| (c == '<' || c == '>') && !command[i + 1..].trim().is_empty())
}

pub fn analyze_command(command: &str) -> CommandAnalysis {
    let segments = split_segments(command);
    let executables: Vec<String> = segments
        .iter()
        .map(|s| executable_of(s))
        .filter(|e| !e.is_empty())
        .collect();
    let mut classification = segments
        .iter()
        .map(|s| classify_segment(s))
        .max()
        .unwrap_or(CommandClass::Safe);

    let redirected = has_redirect(command);
    let substituted = SUBSTITUTION.is_match(command);
    let chained = CHAIN_TOKENS.is_match(command) || segments.len() > 1;
    let uses_network = NETWORKY.iter().any(|p| p.is_match(command));

    // A safe command that is chained, substituted or redirected is no longer
    // plainly safe: a human confirms it.
    let plumbing = chained || substituted || redirected;
    if classification == CommandClass::Safe && plumbing {
        classification = CommandClass::Caution;
    }
    let reason = match classification {
        CommandClass::Forbidden => "forbidden command pattern detected",
        CommandClass::Dangerous => "destructive command detected",
        CommandClass::Caution if plumbing => "command uses chaining, substitution or redirection",
        CommandClass::Caution => "command is not on the known-safe list",
        CommandClass::Safe => "known-safe command",
    };
    CommandAnalysis {
        classification,
        executables,
        uses_network,
        reason,
    }
}

/// Commands whose whole job is "print this file": a path argument outside
/// the allowed roots is an escape, not ordinary shell work.
const FILE_READERS: [&str; 7] = ["cat", "type", "head", "tail", "more", "less", "bat"];

fn reads_outside(command: &str, cwd: &Path, allowed_roots: &[&Path]) -> bool {
    split_segments(command).iter().any(|segment| {
        FILE_READERS.contains(&executable_of(segment).as_str())
            && segment.split_whitespace().skip(1).any(|token| {
                if token.starts_with('-') || !token.contains(['/', '\\']) {
                    return false; // flags and bare names stay in the cwd
                }
                let target = resolve(
                    cwd,
                    Path::new(token.trim_matches(|c| c == '"' || c == '\'')),
                );
                !is_path_inside(cwd, &target)
                    && !allowed_roots.iter().any(|r| is_path_inside(r, &target))
            })
    })
}

pub fn check_command_access(
    command: &str,
    cwd: &Path,
    workspace_root: &Path,
    policy: &CommandPolicy,
    capabilities: &BTreeSet<Capability>,
    mode: SecurityMode,
) -> Decision {
    let analysis = analyze_command(command);

    if !capabilities.contains(&Capability::ProcessExecute) {
        return Decision::missing(Capability::ProcessExecute);
    }
    if !policy.allow_process_spawn {
        return Decision::deny(
            "process execution is disabled by the command policy",
            RiskLevel::High,
        );
    }
    let cwd_allowed = is_path_inside(workspace_root, cwd)
        || policy
            .allowed_working_directories
            .iter()
            .any(|r| is_path_inside(r, cwd));
    if !cwd_allowed {
        return Decision::deny(
            "working directory is outside the workspace",
            RiskLevel::Critical,
        );
    }
    if let Some(first) = analysis.executables.first()
        && policy.denied_commands.iter().any(|d| d == first)
    {
        return Decision::deny(
            format!("command \"{first}\" is denied by policy"),
            RiskLevel::Critical,
        );
    }
    let mut roots: Vec<&Path> = vec![workspace_root];
    roots.extend(
        policy
            .allowed_working_directories
            .iter()
            .map(|p| p.as_path()),
    );
    if reads_outside(command, cwd, &roots) {
        return Decision::deny(
            "command reads a file outside the workspace",
            RiskLevel::Critical,
        );
    }
    if analysis.classification == CommandClass::Forbidden {
        return Decision::deny(format!("blocked: {}", analysis.reason), RiskLevel::Critical);
    }
    if analysis.uses_network
        && !policy.allow_network
        && !capabilities.contains(&Capability::ProcessNetwork)
    {
        return Decision::deny(
            "network access is disabled by the command policy",
            RiskLevel::High,
        );
    }
    match analysis.classification {
        // Never allowed through the agent; permissive only flags that a human
        // could authorize it by hand.
        CommandClass::Dangerous => Decision {
            requires_confirmation: mode == SecurityMode::Permissive,
            ..Decision::deny(
                format!("{} — requires explicit authorization", analysis.reason),
                RiskLevel::Critical,
            )
        },
        CommandClass::Caution => Decision {
            requires_confirmation: true,
            ..Decision::allow(analysis.reason, RiskLevel::Medium)
        },
        _ => Decision::allow(analysis.reason, RiskLevel::Low),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_chains_and_substitutions_into_segments() {
        let segments = split_segments("echo hi && rm -rf /");
        assert_eq!(segments, vec!["echo hi", "rm -rf /"]);
        assert!(split_segments("echo $(whoami)").contains(&"whoami".to_string()));
    }

    #[test]
    fn extracts_the_executable_ignoring_env_assignments() {
        assert_eq!(executable_of("NODE_ENV=test vitest run"), "vitest");
        assert_eq!(executable_of("/usr/bin/git status"), "git");
        assert_eq!(executable_of("\"Cat\" file > out"), "cat");
    }

    #[test]
    fn classifies_commands() {
        for safe in ["git status", "npm test", "ls -la", "tsc --noEmit"] {
            assert_eq!(
                analyze_command(safe).classification,
                CommandClass::Safe,
                "{safe}"
            );
        }
        assert_eq!(
            analyze_command("some-unknown-binary --flag").classification,
            CommandClass::Caution
        );
        assert_eq!(
            analyze_command("git status && git push --force").classification,
            CommandClass::Forbidden
        );
        assert_eq!(
            analyze_command("git status | grep x").classification,
            CommandClass::Caution
        );
        assert_eq!(
            analyze_command("echo hello && rm -rf /").classification,
            CommandClass::Forbidden
        );
        assert_eq!(
            analyze_command("rm notes.txt").classification,
            CommandClass::Dangerous
        );
        assert_eq!(
            analyze_command("echo hi > out.txt").classification,
            CommandClass::Caution
        );
    }

    #[test]
    fn detects_plumbing() {
        let plumbing = "command uses chaining, substitution or redirection";
        assert_eq!(analyze_command("echo $(whoami)").reason, plumbing);
        assert_eq!(analyze_command("echo `whoami`").reason, plumbing);
        assert_eq!(analyze_command("sort < in.txt").reason, plumbing);
        assert!(!has_redirect("echo a >"), "a dangling > redirects nothing");
        assert!(analyze_command("curl https://x").uses_network);
    }
}
