use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::dir_rule_key;
use crate::agent::registry::{Tool, ToolContext, non_empty, parse_input};
use crate::security::ResourceLimit;

const MAX_READ_BYTES: u64 = 256 * 1024;

#[derive(Deserialize)]
struct PathInput {
    path: String,
}

fn path_input(args: &Value) -> Result<PathInput, String> {
    let input: PathInput = parse_input(args)?;
    non_empty("path", &input.path)?;
    Ok(input)
}

pub struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        "read_file"
    }
    fn description(&self) -> &'static str {
        "Read the contents of a file as UTF-8 text."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "minLength": 1, "description": "Path of the file to read"}
            },
            "required": ["path"]
        })
    }
    fn validate(&self, args: &Value) -> Result<(), String> {
        path_input(args).map(|_| ())
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> anyhow::Result<String> {
        let input = path_input(&args).map_err(anyhow::Error::msg)?;
        let resolved = ctx.cwd.join(&input.path);
        let info = tokio::fs::metadata(&resolved).await?;
        if info.is_dir() {
            return Ok(format!("Error: {} is a directory", input.path));
        }
        let max = ctx
            .security
            .resource_limit(ResourceLimit::FileReadBytes)
            .unwrap_or(MAX_READ_BYTES);
        if info.len() > max {
            return Ok(format!(
                "Error: {} is {} bytes; over the {max}-byte limit. Read a narrower file or use bash.",
                input.path,
                info.len()
            ));
        }
        let bytes = tokio::fs::read(&resolved).await?;
        let content = String::from_utf8_lossy(&bytes);
        let lines = content.split('\n').count();
        Ok(format!(
            "{content}\n[read_file: {lines} lines, {} bytes]",
            info.len()
        ))
    }
}

#[derive(Deserialize)]
struct WriteInput {
    path: String,
    content: String,
}

fn write_input(args: &Value) -> Result<WriteInput, String> {
    let input: WriteInput = parse_input(args)?;
    non_empty("path", &input.path)?;
    Ok(input)
}

pub struct WriteFile;

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }
    fn description(&self) -> &'static str {
        "Create or overwrite a file with the given content. Parent directories are created as needed."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "minLength": 1, "description": "Path of the file to write"},
                "content": {"type": "string", "description": "Full new content of the file"}
            },
            "required": ["path", "content"]
        })
    }
    fn mutating(&self) -> bool {
        true
    }
    fn validate(&self, args: &Value) -> Result<(), String> {
        write_input(args).map(|_| ())
    }
    fn rule_key(&self, args: &Value) -> Option<String> {
        write_input(args).ok().map(|i| dir_rule_key(&i.path))
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> anyhow::Result<String> {
        let input = write_input(&args).map_err(anyhow::Error::msg)?;
        let bytes = input.content.len() as u64;
        if let Some(max) = ctx.security.resource_limit(ResourceLimit::FileWriteBytes)
            && bytes > max
        {
            return Ok(format!(
                "Error: refusing to write {bytes} bytes; over the {max}-byte limit. Split the write into smaller files."
            ));
        }
        let resolved = ctx.cwd.join(&input.path);
        if let Some(parent) = resolved.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&resolved, &input.content).await?;
        Ok(format!(
            "Wrote {} bytes to {}",
            input.content.len(),
            input.path
        ))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditInput {
    path: String,
    old_text: String,
    new_text: String,
}

fn edit_input(args: &Value) -> Result<EditInput, String> {
    let input: EditInput = parse_input(args)?;
    non_empty("path", &input.path)?;
    non_empty("oldText", &input.old_text)?;
    Ok(input)
}

/// Exact-string single replacement. Refuses ambiguous edits: if oldText
/// appears more than once the model is told to add surrounding context.
pub struct EditFile;

#[async_trait]
impl Tool for EditFile {
    fn name(&self) -> &'static str {
        "edit_file"
    }
    fn description(&self) -> &'static str {
        "Replace an exact snippet inside a file. oldText must match exactly once; include surrounding lines to disambiguate."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "minLength": 1, "description": "Path of the file to edit"},
                "oldText": {"type": "string", "minLength": 1, "description": "Exact existing text to replace"},
                "newText": {"type": "string", "description": "Replacement text"}
            },
            "required": ["path", "oldText", "newText"]
        })
    }
    fn mutating(&self) -> bool {
        true
    }
    fn validate(&self, args: &Value) -> Result<(), String> {
        edit_input(args).map(|_| ())
    }
    fn rule_key(&self, args: &Value) -> Option<String> {
        edit_input(args).ok().map(|i| dir_rule_key(&i.path))
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> anyhow::Result<String> {
        let input = edit_input(&args).map_err(anyhow::Error::msg)?;
        let resolved = ctx.cwd.join(&input.path);
        let Ok(content) = tokio::fs::read_to_string(&resolved).await else {
            return Ok(format!(
                "Error: cannot read {} (does it exist?)",
                input.path
            ));
        };

        let Some(first) = content.find(&input.old_text) else {
            return Ok(format!(
                "Error: oldText not found in {}. Check exact whitespace and spelling.",
                input.path
            ));
        };
        // Search again one char later so overlapping repeats count as ambiguous.
        let next = first + content[first..].chars().next().map_or(1, char::len_utf8);
        if content[next..].contains(&input.old_text) {
            return Ok(format!(
                "Error: oldText appears multiple times in {}. Add surrounding context to make it unique.",
                input.path
            ));
        }

        let updated = format!(
            "{}{}{}",
            &content[..first],
            input.new_text,
            &content[first + input.old_text.len()..]
        );
        tokio::fs::write(&resolved, updated).await?;
        Ok(format!(
            "Edited {}: replaced {} chars with {} chars",
            input.path,
            input.old_text.chars().count(),
            input.new_text.chars().count()
        ))
    }
}
