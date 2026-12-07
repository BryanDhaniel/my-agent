//! Built-in tools and the shared helpers they use.

mod bash;
mod files;
mod search;

use std::path::Path;
use std::sync::Arc;

use regex::Regex;

pub use bash::RunBash;
pub use files::{EditFile, ReadFile, WriteFile};
pub use search::{Glob, Grep};

use super::registry::ToolRegistry;

pub fn default_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    let tools: [Arc<dyn super::registry::Tool>; 6] = [
        Arc::new(ReadFile),
        Arc::new(WriteFile),
        Arc::new(EditFile),
        Arc::new(RunBash),
        Arc::new(Glob),
        Arc::new(Grep),
    ];
    for tool in tools {
        registry
            .register(tool)
            .expect("built-in tool names are unique");
    }
    registry
}

/// Minimal glob matcher: `*` within a segment, `**` across segments (`**/`
/// also matches zero directories), `?` for one non-separator char. No brace
/// expansion or character classes, on purpose.
pub fn glob_to_regex(glob: &str) -> Regex {
    let chars: Vec<char> = glob.chars().collect();
    let mut source = String::from("^");
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                let mut j = i;
                while chars.get(j) == Some(&'*') {
                    j += 1;
                }
                if chars.get(j) == Some(&'/') {
                    source.push_str("(?:[^/]+/)*");
                    i = j + 1;
                } else {
                    source.push_str(".*");
                    i = j;
                }
                continue;
            }
            '*' => source.push_str("[^/]*"),
            '?' => source.push_str("[^/]"),
            c => source.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    source.push('$');
    Regex::new(&source).expect("escaped glob is always a valid regex")
}

const ALWAYS_SKIP: [&str; 2] = ["node_modules", ".git"];
pub const MAX_FILES: usize = 5_000;

/// Recursively list files under `root` as sorted forward-slash relative
/// paths, skipping `node_modules`/`.git` anywhere and dot-directories at the
/// top level. Symlinks are not followed.
pub fn list_files(root: &Path, limit: usize) -> Vec<String> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>, limit: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() >= limit {
                return;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if kind.is_dir() {
                let skip = ALWAYS_SKIP.contains(&name.as_str())
                    || (rel.is_empty() && name.starts_with('.'));
                if !skip {
                    walk(&entry.path(), &path, out, limit);
                }
            } else if kind.is_file() {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(root, "", &mut files, limit);
    files.sort();
    files
}

/// Allowlist identity for file tools: the directory the change lands in.
pub fn dir_rule_key(path: &str) -> String {
    let trimmed = path.strip_prefix("./").unwrap_or(path);
    match Path::new(trimmed)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
    {
        Some(dir) if !dir.is_empty() && dir != "." => format!("{dir}/"),
        _ => "(project root)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::registry::ToolContext;
    use crate::security::{SecurityManager, SecurityMode, SecurityPolicy};
    use serde_json::json;

    #[test]
    fn glob_handles_star_doublestar_and_question_mark() {
        assert!(glob_to_regex("*.ts").is_match("a.ts"));
        assert!(!glob_to_regex("*.ts").is_match("dir/a.ts"));
        assert!(glob_to_regex("**/*.ts").is_match("deep/nested/a.ts"));
        assert!(glob_to_regex("**/*.ts").is_match("a.ts"));
        assert!(glob_to_regex("src/**/*.ts").is_match("src/nested/b.ts"));
        assert!(!glob_to_regex("src/**/*.ts").is_match("other/b.ts"));
        assert!(glob_to_regex("a?c").is_match("abc"));
        assert!(!glob_to_regex("a?c").is_match("a/c"));
        assert!(glob_to_regex("a.b").is_match("a.b"));
        assert!(!glob_to_regex("a.b").is_match("axb"));
    }

    #[test]
    fn dir_rule_key_names_the_parent_directory() {
        assert_eq!(dir_rule_key("a.txt"), "(project root)");
        assert_eq!(dir_rule_key("./a.txt"), "(project root)");
        assert_eq!(dir_rule_key("./src/a.ts"), "src/");
        assert_eq!(dir_rule_key("src/deep/a.ts"), "src/deep/");
    }

    fn fixture() -> (tempfile::TempDir, ToolContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        std::fs::write(
            root.join("src/a.ts"),
            "export const a = 1;\nconst apple = 2;\n",
        )
        .unwrap();
        std::fs::write(root.join("src/nested/b.ts"), "export const b = 'berry';\n").unwrap();
        std::fs::write(root.join("node_modules/pkg/c.ts"), "berry\n").unwrap();
        std::fs::write(root.join(".hidden/d.ts"), "berry\n").unwrap();
        std::fs::write(root.join("README.md"), "# hello world\n").unwrap();
        std::fs::write(root.join("package.json"), "{}\n").unwrap();
        let ctx = ToolContext {
            cwd: root.to_path_buf(),
            security: std::sync::Arc::new(SecurityManager::new(SecurityPolicy::default_for(
                root,
                SecurityMode::Workspace,
            ))),
        };
        (dir, ctx)
    }

    #[test]
    fn list_files_skips_vendored_and_hidden_dirs() {
        let (dir, _) = fixture();
        assert_eq!(
            list_files(dir.path(), MAX_FILES),
            vec!["README.md", "package.json", "src/a.ts", "src/nested/b.ts"]
        );
    }

    #[tokio::test]
    async fn glob_finds_files_by_pattern() {
        let (_dir, ctx) = fixture();
        let out = default_registry()
            .invoke("glob", &json!({"pattern": "src/**/*.ts"}).to_string(), &ctx)
            .await;
        let lines: Vec<_> = out.lines().filter(|l| l.starts_with("./")).collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert!(lines.iter().any(|l| l.contains("nested/b.ts")));
    }

    #[tokio::test]
    async fn grep_searches_contents_with_include_filter() {
        let (_dir, ctx) = fixture();
        let out = default_registry()
            .invoke(
                "grep",
                &json!({"pattern": "berry", "include": "*.ts"}).to_string(),
                &ctx,
            )
            .await;
        assert_eq!(out, "src/nested/b.ts:1: export const b = 'berry';");
    }

    #[tokio::test]
    async fn grep_reports_invalid_regex() {
        let (_dir, ctx) = fixture();
        let out = default_registry()
            .invoke("grep", &json!({"pattern": "("}).to_string(), &ctx)
            .await;
        assert!(out.starts_with("Error: invalid regex"), "{out}");
    }

    #[tokio::test]
    async fn run_bash_captures_stdout_and_exit_codes() {
        let (_dir, ctx) = fixture();
        let registry = default_registry();
        let ok = registry
            .invoke(
                "run_bash",
                &json!({"command": "echo hello"}).to_string(),
                &ctx,
            )
            .await;
        assert!(ok.contains("exit code: 0"), "{ok}");
        assert!(ok.contains("hello"), "{ok}");
        let fail = registry
            .invoke("run_bash", &json!({"command": "false"}).to_string(), &ctx)
            .await;
        assert!(fail.starts_with("exit code: 1"), "{fail}");
    }

    #[tokio::test]
    async fn run_bash_times_out() {
        let (_dir, ctx) = fixture();
        let out = default_registry()
            .invoke(
                "run_bash",
                &json!({"command": "sleep 5", "timeoutMs": 100}).to_string(),
                &ctx,
            )
            .await;
        assert!(out.starts_with("exit code: signal"), "{out}");
    }

    #[tokio::test]
    async fn edit_file_replaces_exactly_once_and_refuses_ambiguity() {
        let (dir, ctx) = fixture();
        let registry = default_registry();
        let ok = registry
            .invoke(
                "edit_file",
                &json!({"path": "src/a.ts", "oldText": "apple = 2", "newText": "avocado = 3"})
                    .to_string(),
                &ctx,
            )
            .await;
        assert!(ok.starts_with("Edited"), "{ok}");
        let edited = std::fs::read_to_string(dir.path().join("src/a.ts")).unwrap();
        assert!(edited.contains("avocado = 3"));

        let missing = registry
            .invoke(
                "edit_file",
                &json!({"path": "src/a.ts", "oldText": "not present anywhere", "newText": "x"})
                    .to_string(),
                &ctx,
            )
            .await;
        assert!(missing.contains("not found"), "{missing}");

        std::fs::write(dir.path().join("dup.txt"), "same\nsame\n").unwrap();
        let ambiguous = registry
            .invoke(
                "edit_file",
                &json!({"path": "dup.txt", "oldText": "same", "newText": "diff"}).to_string(),
                &ctx,
            )
            .await;
        assert!(ambiguous.contains("multiple times"), "{ambiguous}");
    }

    #[tokio::test]
    async fn write_then_read_round_trips() {
        let (_dir, ctx) = fixture();
        let registry = default_registry();
        let wrote = registry
            .invoke(
                "write_file",
                &json!({"path": "new/dir/x.txt", "content": "a\nb"}).to_string(),
                &ctx,
            )
            .await;
        assert_eq!(wrote, "Wrote 3 bytes to new/dir/x.txt");
        let read = registry
            .invoke(
                "read_file",
                &json!({"path": "new/dir/x.txt"}).to_string(),
                &ctx,
            )
            .await;
        assert_eq!(read, "a\nb\n[read_file: 2 lines, 3 bytes]");
    }

    #[tokio::test]
    async fn rejects_invalid_arguments_with_helpful_output() {
        let (_dir, ctx) = fixture();
        let registry = default_registry();
        let out = registry
            .invoke("read_file", &json!({"nope": true}).to_string(), &ctx)
            .await;
        assert!(out.starts_with("Error: invalid arguments"), "{out}");
        let empty = registry
            .invoke("read_file", &json!({"path": ""}).to_string(), &ctx)
            .await;
        assert!(empty.starts_with("Error: invalid arguments"), "{empty}");
        let bad_json = registry.invoke("read_file", "{nope", &ctx).await;
        assert_eq!(bad_json, "Error: tool arguments were not valid JSON");
        let unknown = registry.invoke("nope", "{}", &ctx).await;
        assert_eq!(unknown, "Error: Unknown tool: nope");
    }
}
