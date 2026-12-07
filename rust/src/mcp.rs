//! MCP: tools served by Model Context Protocol servers, configured in the
//! project's `.my-agent.json` (the same file and shape the TypeScript app
//! reads):
//!
//! ```json
//! { "mcp": { "servers": { "fs": { "command": "npx", "args": ["-y", "server"], "env": {} } } } }
//! ```
//!
//! Each server is a child process spoken to in newline-delimited JSON-RPC
//! over stdio. Its tools join the registry as `mcp__<server>__<tool>`: they
//! are always mutating (so they pass the Permission Gate), and a server that
//! fails to start is reported and skipped, never fatal.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::agent::registry::{Tool, ToolContext};

const CONFIG_FILE: &str = ".my-agent.json";
const PROTOCOL_VERSION: &str = "2025-06-18";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSED: &str = "the server closed the connection";
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ServerConfig {
    pub command: String,
    pub args: Vec<String>,
    /// Added on top of the filtered environment every child gets.
    pub env: Vec<(String, String)>,
}

/// Configured servers by name. A missing or invalid file, or an entry
/// without a `command`, contributes nothing.
pub fn load_config(cwd: &Path) -> Vec<(String, ServerConfig)> {
    let Ok(raw) = std::fs::read_to_string(cwd.join(CONFIG_FILE)) else {
        return Vec::new();
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(Value::Object(servers)) = root.get("mcp").and_then(|m| m.get("servers")) else {
        return Vec::new();
    };
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    servers
        .iter()
        .filter_map(|(name, entry)| {
            let command = entry["command"].as_str()?.to_string();
            let args = entry["args"]
                .as_array()
                .map_or_else(Vec::new, |a| a.iter().map(text).collect());
            let env = entry["env"].as_object().map_or_else(Vec::new, |e| {
                e.iter().map(|(k, v)| (k.clone(), text(v))).collect()
            });
            Some((name.clone(), ServerConfig { command, args, env }))
        })
        .collect()
}

/// Provider tool names allow only `[A-Za-z0-9_-]{1,64}`.
pub fn tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    format!("mcp__{}__{}", clean(server), clean(tool))
        .chars()
        .take(64)
        .collect()
}

struct Io {
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    /// Held so the server is killed when the client goes away.
    _child: Child,
}

impl Io {
    async fn send(&mut self, message: &Value) -> Result<(), String> {
        let line = format!("{message}\n");
        let closed = |e: std::io::Error| match e.kind() {
            std::io::ErrorKind::BrokenPipe => CLOSED.to_string(),
            _ => e.to_string(),
        };
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(closed)?;
        self.stdin.flush().await.map_err(closed)
    }

    async fn notify(&mut self, method: &str) -> Result<(), String> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method }))
            .await
    }

    /// Send a request and wait for its response. Other traffic is skipped:
    /// notifications, responses to abandoned requests, and requests from the
    /// server (answered so it is not left waiting).
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        loop {
            let line = self
                .stdout
                .next_line()
                .await
                .map_err(|e| e.to_string())?
                .ok_or(CLOSED)?;
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(method) = message["method"].as_str() {
                if !message["id"].is_null() {
                    let reply = if method == "ping" {
                        json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} })
                    } else {
                        json!({ "jsonrpc": "2.0", "id": message["id"], "error": { "code": -32601, "message": "method not found" } })
                    };
                    self.send(&reply).await?;
                }
                continue;
            }
            if message["id"] != json!(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(error["message"]
                    .as_str()
                    .unwrap_or("request failed")
                    .to_string());
            }
            return Ok(message["result"].clone());
        }
    }
}

pub struct Client {
    server: String,
    io: tokio::sync::Mutex<Io>,
}

/// A tool as the server describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolInfo {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
}

impl Client {
    /// Spawn, initialize and list tools. `env` is the whole environment the
    /// child starts with, before the server's own `env`.
    pub async fn connect(
        server: &str,
        config: &ServerConfig,
        env: &[(String, String)],
    ) -> Result<(Arc<Client>, Vec<ToolInfo>), String> {
        let mut child = Command::new(&config.command)
            .args(&config.args)
            .env_clear()
            .envs(env.iter().cloned())
            .envs(config.env.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // A server's logs would draw over the TUI.
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("failed to start \"{}\": {e}", config.command))?;
        let io = Io {
            stdin: child.stdin.take().ok_or("no stdin")?,
            stdout: BufReader::new(child.stdout.take().ok_or("no stdout")?).lines(),
            next_id: 0,
            _child: child,
        };
        let client = Arc::new(Client {
            server: server.to_string(),
            io: tokio::sync::Mutex::new(io),
        });
        let tools = tokio::time::timeout(CONNECT_TIMEOUT, client.handshake())
            .await
            .map_err(|_| "timed out while connecting".to_string())??;
        Ok((client, tools))
    }

    async fn handshake(&self) -> Result<Vec<ToolInfo>, String> {
        let mut io = self.io.lock().await;
        io.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "my-agent", "version": env!("CARGO_PKG_VERSION") },
            }),
        )
        .await
        .map_err(|e| format!("failed to connect: {e}"))?;
        io.notify("notifications/initialized").await?;

        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |c| json!({ "cursor": c }));
            let page = io
                .request("tools/list", params)
                .await
                .map_err(|e| format!("tool discovery failed: {e}"))?;
            for tool in page["tools"].as_array().into_iter().flatten() {
                let Some(name) = tool["name"].as_str() else {
                    continue;
                };
                tools.push(ToolInfo {
                    name: name.to_string(),
                    description: tool["description"].as_str().map(str::to_string),
                    input_schema: tool["inputSchema"].clone(),
                });
            }
            match page["nextCursor"].as_str() {
                Some(next) => cursor = Some(next.to_string()),
                None => return Ok(tools),
            }
        }
    }

    /// The tool's text output; a tool-reported failure comes back as
    /// `Error: …` text, a protocol failure as `Err`.
    pub async fn call(&self, tool: &str, args: Value) -> Result<String, String> {
        let request = async {
            let mut io = self.io.lock().await;
            io.request("tools/call", json!({ "name": tool, "arguments": args }))
                .await
        };
        let result = tokio::time::timeout(CALL_TIMEOUT, request)
            .await
            .map_err(|_| format!("timed out after {}s", CALL_TIMEOUT.as_secs()))??;
        let text: Vec<&str> = result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["type"] == "text")
            .filter_map(|c| c["text"].as_str())
            .collect();
        let text = text.join("\n");
        Ok(if result["isError"] == true {
            format!("Error: {text}")
        } else {
            text
        })
    }
}

/// One MCP tool, adapted to look like a native one.
pub struct McpTool {
    client: Arc<Client>,
    remote: String,
    // shortcut: leaked once per tool at startup; fine while servers are not reconnected.
    name: &'static str,
    description: &'static str,
    schema: Value,
}

impl McpTool {
    pub fn new(client: Arc<Client>, info: ToolInfo) -> Self {
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        let description = info
            .description
            .unwrap_or_else(|| format!("MCP tool: {} ({})", info.name, client.server));
        let schema = if info.input_schema.is_object() {
            info.input_schema
        } else {
            json!({ "type": "object", "properties": {} })
        };
        Self {
            name: leak(tool_name(&client.server, &info.name)),
            description: leak(description),
            remote: info.name,
            client,
            schema,
        }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn parameters(&self) -> Value {
        self.schema.clone()
    }
    /// Third-party code with unknown effects.
    fn mutating(&self) -> bool {
        true
    }
    /// The server validates against its own schema.
    fn validate(&self, args: &Value) -> Result<(), String> {
        if args.is_object() {
            Ok(())
        } else {
            Err("expected an object".into())
        }
    }
    fn rule_key(&self, _args: &Value) -> Option<String> {
        Some(self.name.to_string())
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> anyhow::Result<String> {
        Ok(self
            .client
            .call(&self.remote, args)
            .await
            .unwrap_or_else(|e| format!("Error calling MCP tool \"{}\": {e}", self.name)))
    }
}

/// Connect every configured server in parallel. Returns their tools and one
/// status line per server.
pub async fn connect_all(
    cwd: &Path,
    env: &[(String, String)],
) -> (Vec<Arc<dyn Tool>>, Vec<String>) {
    let servers = load_config(cwd);
    let results = futures::future::join_all(
        servers
            .iter()
            .map(|(name, config)| Client::connect(name, config, env)),
    )
    .await;
    let (mut tools, mut statuses): (Vec<Arc<dyn Tool>>, Vec<String>) = (Vec::new(), Vec::new());
    for ((name, _), result) in servers.iter().zip(results) {
        match result {
            Ok((client, infos)) => {
                statuses.push(format!("mcp · {name} connected ({} tools)", infos.len()));
                tools.extend(
                    infos
                        .into_iter()
                        .map(|info| Arc::new(McpTool::new(client.clone(), info)) as Arc<dyn Tool>),
                );
            }
            Err(e) => statuses.push(format!("mcp · {name} failed — {e}")),
        }
    }
    (tools, statuses)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A canned server: answers initialize (id 1) and tools/list (id 2),
    /// then every call in order.
    const FAKE_SERVER: &str = r#"
read l; echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"t","version":"1"}}}'
read l
read l
echo '{"jsonrpc":"2.0","method":"notifications/message","params":{}}'
echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo.it","description":"Echo","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}},{"name":"bare"}]}}'
i=3
while read l; do
  case "$l" in
    *boom*) echo "{\"jsonrpc\":\"2.0\",\"id\":$i,\"result\":{\"isError\":true,\"content\":[{\"type\":\"text\",\"text\":\"bad\"}]}}" ;;
    *) echo "{\"jsonrpc\":\"2.0\",\"id\":$i,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"got\"},{\"type\":\"image\",\"data\":\"x\"},{\"type\":\"text\",\"text\":\"it\"}]}}" ;;
  esac
  i=$((i+1))
done
"#;

    fn env() -> Vec<(String, String)> {
        vec![("PATH".into(), std::env::var("PATH").unwrap_or_default())]
    }

    fn write_config(dir: &Path, servers: Value) {
        std::fs::write(
            dir.join(CONFIG_FILE),
            json!({ "mcp": { "servers": servers } }).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn loads_config_leniently() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_config(dir.path()).is_empty(), "missing file");
        write_config(
            dir.path(),
            json!({ "a": { "command": "x", "args": ["-p", 8], "env": { "K": 1 } }, "b": { "args": [] }, "c": 3 }),
        );
        assert_eq!(
            load_config(dir.path()),
            vec![(
                "a".into(),
                ServerConfig {
                    command: "x".into(),
                    args: vec!["-p".into(), "8".into()],
                    env: vec![("K".into(), "1".into())],
                }
            )]
        );
        std::fs::write(dir.path().join(CONFIG_FILE), "{oops").unwrap();
        assert!(load_config(dir.path()).is_empty());
    }

    #[test]
    fn names_fit_provider_rules() {
        assert_eq!(
            tool_name("my server", "read.file"),
            "mcp__my_server__read_file"
        );
        assert_eq!(tool_name("s", &"x".repeat(100)).len(), 64);
    }

    #[tokio::test]
    async fn connects_lists_and_calls_and_reports_failures() {
        let dir = tempfile::tempdir().unwrap();
        write_config(
            dir.path(),
            json!({
                "fake": { "command": "sh", "args": ["-c", FAKE_SERVER] },
                "gone": { "command": "/nonexistent/server" },
            }),
        );
        let (tools, statuses) = connect_all(dir.path(), &env()).await;
        assert_eq!(statuses[0], "mcp · fake connected (2 tools)");
        assert!(
            statuses[1].starts_with("mcp · gone failed — failed to start"),
            "{statuses:?}"
        );

        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert_eq!(names, vec!["mcp__fake__echo_it", "mcp__fake__bare"]);
        assert!(tools[0].mutating());
        assert_eq!(tools[1].description(), "MCP tool: bare (fake)");
        assert_eq!(tools[1].parameters()["type"], "object");
        assert!(tools[0].validate(&json!([])).is_err());

        let ctx = ToolContext {
            cwd: dir.path().into(),
            security: Arc::new(crate::security::SecurityManager::new(
                crate::security::SecurityPolicy::default_for(
                    dir.path(),
                    crate::security::SecurityMode::Workspace,
                ),
            )),
        };
        assert_eq!(
            tools[0]
                .execute(json!({ "text": "hi" }), &ctx)
                .await
                .unwrap(),
            "got\nit"
        );
        assert_eq!(
            tools[0]
                .execute(json!({ "text": "boom" }), &ctx)
                .await
                .unwrap(),
            "Error: bad"
        );
    }

    #[tokio::test]
    async fn a_server_that_exits_is_a_failed_status() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), json!({ "dead": { "command": "true" } }));
        let (tools, statuses) = connect_all(dir.path(), &env()).await;
        assert!(tools.is_empty());
        assert_eq!(
            statuses,
            vec!["mcp · dead failed — failed to connect: the server closed the connection"]
        );
    }
}
