use async_trait::async_trait;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{MAX_FILES, glob_to_regex, list_files};
use crate::agent::registry::{Tool, ToolContext, non_empty, parse_input};

const MAX_GLOB_RESULTS: usize = 200;
const MAX_MATCH_LINES: usize = 100;

#[derive(Deserialize)]
struct GlobInput {
    pattern: String,
}

fn glob_input(args: &Value) -> Result<GlobInput, String> {
    let input: GlobInput = parse_input(args)?;
    non_empty("pattern", &input.pattern)?;
    Ok(input)
}

pub struct Glob;

#[async_trait]
impl Tool for Glob {
    fn name(&self) -> &'static str {
        "glob"
    }
    fn description(&self) -> &'static str {
        "Find files by glob pattern (supports ** across directories). Returns up to 200 relative paths."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Glob pattern relative to the project root, e.g. \"src/**/*.ts\" or \"*.json\""
                }
            },
            "required": ["pattern"]
        })
    }
    fn validate(&self, args: &Value) -> Result<(), String> {
        glob_input(args).map(|_| ())
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> anyhow::Result<String> {
        let input = glob_input(&args).map_err(anyhow::Error::msg)?;
        let matcher = glob_to_regex(input.pattern.strip_prefix("./").unwrap_or(&input.pattern));
        let root = ctx.cwd.clone();
        let files = tokio::task::spawn_blocking(move || list_files(&root, MAX_FILES)).await?;
        let matches: Vec<&String> = files.iter().filter(|f| matcher.is_match(f)).collect();

        if matches.is_empty() {
            return Ok(format!("No files match {}", input.pattern));
        }
        let mut out: Vec<String> = matches
            .iter()
            .take(MAX_GLOB_RESULTS)
            .map(|m| format!("./{m}"))
            .collect();
        if matches.len() > MAX_GLOB_RESULTS {
            out.push(format!("[glob: showing first {MAX_GLOB_RESULTS} matches]"));
        }
        Ok(out.join("\n"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrepInput {
    pattern: String,
    include: Option<String>,
    ignore_case: Option<bool>,
}

fn grep_input(args: &Value) -> Result<GrepInput, String> {
    let input: GrepInput = parse_input(args)?;
    non_empty("pattern", &input.pattern)?;
    Ok(input)
}

pub struct Grep;

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &'static str {
        "grep"
    }
    fn description(&self) -> &'static str {
        "Search file contents with a regular expression across the project tree. Returns path:line matches. Use include to filter which files are searched."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "minLength": 1, "description": "Regular expression to search for"},
                "include": {"type": "string", "description": "Only search files matching this glob, e.g. \"*.ts\""},
                "ignoreCase": {"type": "boolean", "description": "Case-insensitive search"}
            },
            "required": ["pattern"]
        })
    }
    fn validate(&self, args: &Value) -> Result<(), String> {
        grep_input(args).map(|_| ())
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> anyhow::Result<String> {
        let input = grep_input(&args).map_err(anyhow::Error::msg)?;
        let regex = match RegexBuilder::new(&input.pattern)
            .case_insensitive(input.ignore_case.unwrap_or(false))
            .build()
        {
            Ok(r) => r,
            Err(e) => return Ok(format!("Error: invalid regex — {e}")),
        };
        let include = input
            .include
            .as_deref()
            .map(|g| glob_to_regex(g.strip_prefix("./").unwrap_or(g)));
        let root = ctx.cwd.clone();

        let output = tokio::task::spawn_blocking(move || {
            let mut lines = Vec::new();
            let mut truncated = false;
            let files = list_files(&root, MAX_FILES);
            'files: for rel in &files {
                if let Some(m) = &include {
                    let base = rel.rsplit('/').next().unwrap_or(rel);
                    if !m.is_match(rel) && !m.is_match(base) {
                        continue;
                    }
                }
                let Ok(bytes) = std::fs::read(root.join(rel)) else {
                    continue;
                };
                let content = String::from_utf8_lossy(&bytes);
                if content.contains('\0') {
                    continue; // binary
                }
                for (i, line) in content.split('\n').enumerate() {
                    if !regex.is_match(line) {
                        continue;
                    }
                    if lines.len() >= MAX_MATCH_LINES {
                        truncated = true;
                        break 'files;
                    }
                    lines.push(format!("{rel}:{}: {}", i + 1, line.trim_end()));
                }
            }
            if lines.is_empty() {
                return "No matches.".to_string();
            }
            if truncated {
                lines.push(format!(
                    "[grep stopped at {MAX_MATCH_LINES} matches — narrow the search]"
                ));
            }
            lines.join("\n")
        })
        .await?;
        Ok(output)
    }
}
