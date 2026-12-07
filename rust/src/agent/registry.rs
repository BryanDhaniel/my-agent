//! Holds the Tools the model may request, validates arguments, and produces
//! the wire-format specs for Providers.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::security::SecurityManager;

/// What a Tool needs from the environment when it executes.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    /// Resource limits and the filtered environment come from here.
    pub security: Arc<SecurityManager>,
}

/// Structural description handed to Providers (they convert to vendor shapes).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    /// JSON Schema of the arguments.
    fn parameters(&self) -> Value;
    /// Mutating tools go through the Permission Gate before executing.
    fn mutating(&self) -> bool {
        false
    }
    /// Check arguments without executing; `Err` lists the issues.
    fn validate(&self, args: &Value) -> Result<(), String>;
    /// Session-allowlist identity: approving "always" for one key approves
    /// every later call with the same key. `None` means every call prompts.
    fn rule_key(&self, _args: &Value) -> Option<String> {
        None
    }
    /// Machine-facing result text fed back to the model as the Tool Result.
    async fn execute(&self, args: Value, ctx: &ToolContext) -> anyhow::Result<String>;
}

/// Deserialize tool arguments, phrasing serde's error as an argument issue.
pub fn parse_input<T: DeserializeOwned>(args: &Value) -> Result<T, String> {
    T::deserialize(args).map_err(|e| e.to_string())
}

/// The `z.string().min(1)` check.
pub fn non_empty(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        Err(format!("{field}: must contain at least 1 character"))
    } else {
        Ok(())
    }
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) -> anyhow::Result<()> {
        if self.get(tool.name()).is_some() {
            anyhow::bail!("Tool already registered: {}", tool.name());
        }
        self.tools.push(tool);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.name() == name).cloned()
    }

    /// Validate arguments without executing; returns the parsed JSON.
    pub fn parse(&self, name: &str, arguments_json: &str) -> Result<Value, String> {
        let tool = self
            .get(name)
            .ok_or_else(|| format!("Unknown tool: {name}"))?;
        let raw = if arguments_json.is_empty() {
            "{}"
        } else {
            arguments_json
        };
        let input: Value = serde_json::from_str(raw)
            .map_err(|_| "tool arguments were not valid JSON".to_string())?;
        tool.validate(&input)
            .map_err(|issues| format!("invalid arguments — {issues}"))?;
        Ok(input)
    }

    /// Validate and execute; never fails — failures become `Error: …` output.
    pub async fn invoke(&self, name: &str, arguments_json: &str, ctx: &ToolContext) -> String {
        let input = match self.parse(name, arguments_json) {
            Ok(input) => input,
            Err(e) => return format!("Error: {e}"),
        };
        let tool = self.get(name).expect("parse succeeded so the tool exists");
        match tool.execute(input, ctx).await {
            Ok(output) => output,
            Err(e) => format!("Error: {e}"),
        }
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .map(|t| ToolSpec {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            })
            .collect()
    }
}
