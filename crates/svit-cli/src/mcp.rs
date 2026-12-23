//! MCP servers attached as ports: `--mcp <name>=<command> [args]`.
//!
//! Each tool the server lists when it starts becomes the port
//! `<name>.<tool>`, so Lisp calls it with `port-call` like any other host
//! integration. The server is host code the person chose to run; scripts can
//! only call the tools it listed at attach time.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value as Json, json};
use svit::{Port, PortContext, PortDescriptor, PortResult, Ports};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

const PROTOCOL_VERSION: &str = "2025-06-18";
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const START_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MESSAGE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TOOLS: usize = 128;
/// Variables an MCP server inherits; anything else it needs is passed by
/// name with `--mcp-env`, so model and provider keys stay with svit.
const INHERITED_ENV: [&str; 4] = ["PATH", "HOME", "LANG", "TMPDIR"];

struct Connection {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Connection {
    async fn notify(&mut self, method: &str) -> Result<(), String> {
        let message = json!({"jsonrpc": "2.0", "method": method});
        self.write(&message).await
    }

    async fn request(&mut self, method: &str, params: Json) -> Result<Json, String> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.write(&message).await?;
        loop {
            let mut line = Vec::new();
            // THREAT[TM-CAP-010]: Server output is untrusted and bounded.
            let read = (&mut self.stdout)
                .take(MAX_MESSAGE_BYTES + 1)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|_| "MCP server stopped".to_owned())?;
            if read == 0 {
                return Err("MCP server stopped".into());
            }
            if line.len() as u64 > MAX_MESSAGE_BYTES {
                return Err("MCP response too large".into());
            }
            let Ok(response) = serde_json::from_slice::<Json>(&line) else {
                continue;
            };
            // Requests and notifications from the server are not answered.
            if response.get("method").is_some() || response["id"] != json!(id) {
                continue;
            }
            if let Some(error) = response.get("error") {
                let message = error["message"].as_str().unwrap_or("MCP error");
                return Err(message.chars().take(500).collect());
            }
            return Ok(response["result"].clone());
        }
    }

    async fn write(&mut self, message: &Json) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(message).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .map_err(|_| "MCP server stopped".to_owned())?;
        self.stdin
            .flush()
            .await
            .map_err(|_| "MCP server stopped".to_owned())
    }
}

/// One tool of an attached server.
struct McpTool {
    connection: Arc<Mutex<Connection>>,
    tool: String,
    description: String,
    input_schema: Json,
    server: String,
}

#[svit::async_trait]
impl Port for McpTool {
    fn descriptor(&self) -> PortDescriptor {
        PortDescriptor::new(self.description.clone(), self.input_schema.clone())
            .effect("external")
            .output("The tool's structured content, its text parsed as JSON when it is JSON, or the text.")
            .limits([
                format!("Runs in the MCP server `{}`, outside the process transaction.", self.server),
                "60 second timeout; 4 MiB response.".to_owned(),
            ])
    }

    async fn execute(&self, _context: PortContext, arguments: Json) -> PortResult {
        let mut connection = self.connection.lock().await;
        let call = connection.request(
            "tools/call",
            json!({"name": self.tool, "arguments": arguments}),
        );
        let result = match tokio::time::timeout(CALL_TIMEOUT, call).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => return PortResult::error(error),
            Err(_) => return PortResult::error("MCP tool call timed out"),
        };
        let text: String = result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if result["isError"] == json!(true) {
            return PortResult::error(text);
        }
        if let Some(structured) = result.get("structuredContent") {
            return PortResult::success(structured.clone());
        }
        match serde_json::from_str::<Json>(&text) {
            Ok(value) => PortResult::success(value),
            Err(_) => PortResult::text(text),
        }
    }
}

/// Starts every `--mcp` server and registers its tools.
pub(crate) async fn attach(
    mut ports: Ports,
    specs: &[String],
    env: &[String],
) -> Result<Ports, String> {
    for spec in specs {
        let Some((name, command)) = spec.split_once('=') else {
            return Err(format!("--mcp expects <name>=<command> [args], got {spec}"));
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        {
            return Err(format!("invalid MCP server name {name}"));
        }
        let mut words = command.split_whitespace();
        let Some(program) = words.next() else {
            return Err(format!("--mcp {name} has no command"));
        };
        let tools = tokio::time::timeout(START_TIMEOUT, start(name, program, words, env))
            .await
            .map_err(|_| format!("MCP server {name} did not start in time"))??;
        for tool in tools {
            ports = ports.port(format!("{name}.{}", tool.tool), Box::new(tool));
        }
    }
    Ok(ports)
}

/// The whole environment of an MCP server.
fn server_env(named: &[String]) -> Vec<(String, String)> {
    // THREAT[TM-CAP-010]: The server gets only these variables, never svit's
    // model keys or other secrets unless the person names them.
    INHERITED_ENV
        .iter()
        .copied()
        .chain(named.iter().map(String::as_str))
        .filter_map(|name| {
            std::env::var(name)
                .ok()
                .map(|value| (name.to_owned(), value))
        })
        .collect()
}

async fn start(
    server: &str,
    program: &str,
    args: impl Iterator<Item = &str>,
    env: &[String],
) -> Result<Vec<McpTool>, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(server_env(env))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start MCP server {server}: {error}"))?;
    let stdin = child.stdin.take().ok_or("MCP server has no stdin")?;
    let stdout = BufReader::new(child.stdout.take().ok_or("MCP server has no stdout")?);
    let mut connection = Connection {
        _child: child,
        stdin,
        stdout,
        next_id: 0,
    };
    let failed = |error: String| format!("MCP server {server}: {error}");
    connection
        .request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "svit", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
        .await
        .map_err(failed)?;
    connection
        .notify("notifications/initialized")
        .await
        .map_err(failed)?;
    let mut listed = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let params = match &cursor {
            Some(cursor) => json!({"cursor": cursor}),
            None => json!({}),
        };
        let page = connection
            .request("tools/list", params)
            .await
            .map_err(failed)?;
        listed.extend(page["tools"].as_array().cloned().unwrap_or_default());
        if listed.len() > MAX_TOOLS {
            return Err(failed(format!("lists more than {MAX_TOOLS} tools")));
        }
        match page["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    let connection = Arc::new(Mutex::new(connection));
    let mut tools = Vec::new();
    for tool in listed {
        let Some(name) = tool["name"].as_str() else {
            continue;
        };
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        {
            return Err(failed(format!("tool name {name:?} is not a port name")));
        }
        tools.push(McpTool {
            connection: connection.clone(),
            tool: name.to_owned(),
            description: tool["description"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(2000)
                .collect(),
            input_schema: tool
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"})),
            server: server.to_owned(),
        });
    }
    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_inherit_only_named_variables_tm_cap_010() {
        // Cargo sets CARGO_PKG_NAME for every test run.
        let names =
            |env: Vec<(String, String)>| env.into_iter().map(|(name, _)| name).collect::<Vec<_>>();
        let default = names(server_env(&[]));
        assert!(default.contains(&"PATH".to_owned()));
        assert!(!default.contains(&"CARGO_PKG_NAME".to_owned()));
        let named = names(server_env(&["CARGO_PKG_NAME".to_owned()]));
        assert!(named.contains(&"CARGO_PKG_NAME".to_owned()));
    }
}
