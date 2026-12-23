//! `svit serve`: one long-lived process exposed as an MCP server on stdio,
//! with hot reload of instructions and `/lib` scripts.
//!
//! Decision: the daemon is a client of the public `svit` API like every other
//! command. It owns one running `Svit` for its instance, so a coding agent
//! keeps one warm process across many calls instead of reopening the store
//! for each command. Requests are handled one at a time; reloads run between
//! requests, so a reload never lands inside a turn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value as Json, json};
use svit::{Inbox, Journal, Message, MessageRole, Script, Svit, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::inspect::Query;
use crate::{
    DEFAULT_MODEL, DEFAULT_TURN_TIMEOUT_SECS, Host, Models, Options, entry_json, grants, open,
    parse_value, text,
};

/// How often watched files are checked.
const RELOAD_INTERVAL: Duration = Duration::from_millis(250);

/// MCP protocol revision this server implements.
const PROTOCOL_VERSION: &str = "2025-06-18";

struct Running {
    svit: Svit,
    inbox: Inbox,
    journal: Journal,
    /// Inbox messages left by an earlier run, answered before the next send.
    pending: usize,
}

struct Server<'a> {
    home: &'a Path,
    instance: &'a str,
    options: &'a Options,
    host: &'a Host,
    models: Models,
    running: Option<Running>,
    instructions: Option<(PathBuf, Option<SystemTime>)>,
    lib: Option<(PathBuf, BTreeMap<String, SystemTime>)>,
    /// Last seen modification time of the instance's `grants.json`.
    approvals: Option<SystemTime>,
}

/// Serves MCP JSON-RPC, one message per line, until `reader` ends.
pub(crate) async fn serve(
    home: &Path,
    instance: &str,
    options: &Options,
    host: &Host,
    reader: impl AsyncBufRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> Result<(), String> {
    let mut server = Server {
        home,
        instance,
        options,
        host,
        models: Models::new(options)?,
        running: None,
        instructions: options.watch_instructions.clone().map(|path| (path, None)),
        lib: options.watch_lib.clone().map(|dir| (dir, BTreeMap::new())),
        approvals: None,
    };
    server.reload().await?;
    let mut lines = reader.lines();
    let mut ticker = tokio::time::interval(RELOAD_INTERVAL);
    let (queries, mut inspector) = tokio::sync::mpsc::channel::<Query>(16);
    if let Some(port) = options.inspect {
        let port = crate::inspect::start(port, queries).await?;
        eprintln!("svit serve: inspector at http://127.0.0.1:{port}/");
    } else {
        drop(queries);
    }
    loop {
        tokio::select! {
            Some(query) = inspector.recv() => {
                let result = match query.tool {
                    "read" => server.read(&query.arguments),
                    "ls" => server.ls(&query.arguments),
                    _ => server.log(&query.arguments).await,
                };
                let _ = query.reply.send(result);
            }
            line = lines.next_line() => {
                let Some(line) = line.map_err(|error| error.to_string())? else {
                    break;
                };
                if line.trim().is_empty() {
                    continue;
                }
                if let Some(response) = server.handle(&line).await {
                    let mut bytes = serde_json::to_vec(&response).map_err(text)?;
                    bytes.push(b'\n');
                    writer.write_all(&bytes).await.map_err(|error| error.to_string())?;
                    writer.flush().await.map_err(|error| error.to_string())?;
                }
            }
            _ = ticker.tick() => {
                if let Err(error) = server.reload().await {
                    eprintln!("svit serve: reload failed: {error}");
                }
            }
        }
    }
    server.stop().await
}

impl Server<'_> {
    /// Starts the process on first use and applies watched-file changes.
    async fn reload(&mut self) -> Result<(), String> {
        let mut restart = self.running.is_none();
        if let Some((path, seen)) = &mut self.instructions {
            let modified = std::fs::metadata(&*path)
                .and_then(|meta| meta.modified())
                .ok();
            if modified != *seen {
                *seen = modified;
                restart = true;
            }
        }
        // A grant approved with `svit grant` applies from the next request.
        let approvals = std::fs::metadata(crate::approvals::path(self.home, self.instance)?)
            .and_then(|meta| meta.modified())
            .ok();
        if approvals != self.approvals {
            self.approvals = approvals;
            restart = true;
        }
        if restart {
            self.stop().await?;
            self.start().await?;
        }
        self.sync_lib().await
    }

    /// Writes each changed `<dir>/<name>.lisp` to `/lib/<name>`.
    async fn sync_lib(&mut self) -> Result<(), String> {
        let (Some((dir, seen)), Some(running)) = (&mut self.lib, &mut self.running) else {
            return Ok(());
        };
        let Ok(entries) = std::fs::read_dir(&*dir) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .filter(|_| path.extension().is_some_and(|ext| ext == "lisp"))
            else {
                continue;
            };
            let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
                continue;
            };
            if seen.get(name) == Some(&modified) {
                continue;
            }
            seen.insert(name.to_owned(), modified);
            let source = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
            // An invalid script is reported and skipped; the committed
            // version stays until the file is fixed.
            if let Err(error) = running
                .svit
                .write(&format!("/lib/{name}"), Value::Script(Script::new(source)))
                .await
            {
                eprintln!("svit serve: /lib/{name} not updated: {error}");
            }
        }
        Ok(())
    }

    async fn start(&mut self) -> Result<(), String> {
        let instructions = match &self.instructions {
            Some((path, _)) => Some(
                std::fs::read_to_string(path)
                    .map_err(|error| format!("cannot read instructions: {error}"))?,
            ),
            None => self.options.instructions.clone(),
        };
        let model = self.options.model.as_deref().unwrap_or(DEFAULT_MODEL);
        let reasoner = self.models.reasoner(self.host, model)?;
        let ports = grants(
            self.options,
            &crate::approvals::Approvals::load(self.home, self.instance)?,
            &reasoner,
            &self.models,
        )
        .await?;
        let process = open(self.home, self.instance, self.options, true).await?;
        let pending = match process.read("/inbox").map_err(text)? {
            Some(Value::Array(items)) => items.len(),
            _ => 0,
        };
        let mut builder = Svit::persisted(process)
            .map_err(text)?
            .reasoner(reasoner)
            .ports(ports);
        if let Some(instructions) = instructions {
            builder = builder.instructions(instructions);
        }
        if let Some(max) = self.options.max_iterations {
            builder = builder.max_iterations(max);
        }
        let mut svit = builder.build().await.map_err(text)?;
        let journal = svit.journal_tail().await.map_err(text)?;
        let inbox = svit.inbox();
        svit.start().map_err(text)?;
        self.running = Some(Running {
            svit,
            inbox,
            journal,
            pending,
        });
        // A restarted process re-reads every watched script.
        if let Some((_, seen)) = &mut self.lib {
            seen.clear();
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<(), String> {
        if let Some(mut running) = self.running.take() {
            drop(running.inbox);
            running.svit.block().await.map_err(text)?;
        }
        Ok(())
    }

    async fn handle(&mut self, line: &str) -> Option<Json> {
        let request: Json = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(error) => return Some(rpc_error(Json::Null, -32700, &error.to_string())),
        };
        let id = request.get("id").cloned()?;
        let params = request.get("params").cloned().unwrap_or(json!({}));
        let result = match request["method"].as_str().unwrap_or_default() {
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "svit", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "Each tool acts on one persisted Svit process. `send` runs one agent turn; the others read or change process state directly.",
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools()})),
            "tools/call" => Ok(self.call(&params).await),
            method => Err(rpc_error(
                id.clone(),
                -32601,
                &format!("unknown method {method}"),
            )),
        };
        Some(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => error,
        })
    }

    async fn call(&mut self, params: &Json) -> Json {
        let arguments = &params["arguments"];
        let result = match params["name"].as_str().unwrap_or_default() {
            "send" => self.send(arguments).await,
            "read" => self.read(arguments),
            "ls" => self.ls(arguments),
            "write" => self.write(arguments).await,
            "exec" => self.exec(arguments).await,
            "log" => self.log(arguments).await,
            name => Err(format!("unknown tool {name}")),
        };
        match result {
            Ok(value) => json!({
                "content": [{"type": "text", "text": value.to_string()}],
                "structuredContent": value,
                "isError": false,
            }),
            Err(error) => json!({
                "content": [{"type": "text", "text": error}],
                "isError": true,
            }),
        }
    }

    fn running(&mut self) -> Result<&mut Running, String> {
        self.running
            .as_mut()
            .ok_or_else(|| "the process is not running".to_owned())
    }

    async fn send(&mut self, arguments: &Json) -> Result<Json, String> {
        let message = arguments["text"]
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or("text is required")?
            .to_owned();
        let timeout = Duration::from_secs(
            arguments["timeout_secs"]
                .as_u64()
                .or(self.options.timeout)
                .unwrap_or(DEFAULT_TURN_TIMEOUT_SECS),
        );
        let running = self.running()?;
        running
            .inbox
            .send(Message::user(message))
            .await
            .map_err(text)?;
        let mut remaining = std::mem::take(&mut running.pending) + 1;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut entries = Vec::new();
        let mut reply = None;
        while remaining > 0 {
            let entry = match tokio::time::timeout_at(deadline, running.journal.next()).await {
                Ok(Ok(Some(entry))) => entry,
                Ok(Ok(None)) => return Err("the process loop stopped".into()),
                Ok(Err(error)) => return Err(error.to_string()),
                Err(_) => return Err("timed out waiting for the turn to finish".into()),
            };
            if let Some(message) = entry.message()
                && message.role == MessageRole::Agent
            {
                reply = message.text().map(str::to_owned);
            }
            if entry.completes_turn() {
                remaining -= 1;
            }
            entries.push(entry_json(&entry));
        }
        Ok(json!({"reply": reply, "entries": entries}))
    }

    fn read(&mut self, arguments: &Json) -> Result<Json, String> {
        let path = path_argument(arguments)?;
        let running = self.running()?;
        let (value, version) = running.svit.read_versioned(path).map_err(text)?;
        Ok(json!({"path": path, "version": version, "value": value.map(|value| value.to_json())}))
    }

    fn ls(&mut self, arguments: &Json) -> Result<Json, String> {
        let path = arguments["path"].as_str().unwrap_or("/");
        if !path.starts_with('/') {
            return Err("path must be an absolute process path".into());
        }
        let running = self.running()?;
        let entries = running.svit.discover(path).map_err(text)?;
        Ok(json!({"path": path, "entries": entries}))
    }

    async fn write(&mut self, arguments: &Json) -> Result<Json, String> {
        let path = path_argument(arguments)?.to_owned();
        let value = Value::from_json(arguments["value"].clone()).map_err(text)?;
        let running = self.running()?;
        let change = running.svit.write(&path, value).await.map_err(text)?;
        Ok(json!({"version": change.version(), "paths": change.paths()}))
    }

    async fn exec(&mut self, arguments: &Json) -> Result<Json, String> {
        let path = path_argument(arguments)?.to_owned();
        let input = match arguments.get("input") {
            Some(Json::String(source)) => parse_value(source)?,
            Some(value) => Value::from_json(value.clone()).map_err(text)?,
            None => Value::Null,
        };
        let running = self.running()?;
        let activation = running.svit.exec(&path, input).await.map_err(text)?;
        Ok(json!({
            "output": activation.output.to_json(),
            "version": activation.version,
            "changed": activation.changed,
            "logs": activation.logs.iter().map(|log| log.message.clone()).collect::<Vec<_>>(),
        }))
    }

    async fn log(&mut self, arguments: &Json) -> Result<Json, String> {
        let after = arguments["after"].as_u64().unwrap_or(0);
        let limit = arguments["limit"].as_u64().unwrap_or(100) as usize;
        let running = self.running()?;
        let entries = running
            .svit
            .journal_after(after)
            .read(after, limit)
            .await
            .map_err(text)?;
        Ok(json!({"entries": entries.iter().map(entry_json).collect::<Vec<_>>()}))
    }
}

fn path_argument(arguments: &Json) -> Result<&str, String> {
    arguments["path"]
        .as_str()
        .filter(|path| path.starts_with('/'))
        .ok_or_else(|| "path must be an absolute process path".to_owned())
}

fn rpc_error(id: Json, code: i64, message: &str) -> Json {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn tools() -> Json {
    let object = |properties: Json, required: &[&str]| json!({"type": "object", "properties": properties, "required": required});
    json!([
        {
            "name": "send",
            "description": "Send a user message to the Svit agent and wait for its reply. Returns the reply and the journal entries of the turn (commits with changed paths, events).",
            "inputSchema": object(json!({
                "text": {"type": "string"},
                "timeout_secs": {"type": "integer", "minimum": 1}
            }), &["text"]),
        },
        {
            "name": "read",
            "description": "Read one committed value of the process, such as /memory or /lib/<name>.",
            "inputSchema": object(json!({"path": {"type": "string"}}), &["path"]),
        },
        {
            "name": "ls",
            "description": "List child names under a process path (default /).",
            "inputSchema": object(json!({"path": {"type": "string"}}), &[]),
        },
        {
            "name": "write",
            "description": "Commit one JSON value at a process path.",
            "inputSchema": object(json!({"path": {"type": "string"}, "value": {}}), &["path", "value"]),
        },
        {
            "name": "exec",
            "description": "Run one /lib script activation with an optional JSON input.",
            "inputSchema": object(json!({"path": {"type": "string"}, "input": {}}), &["path"]),
        },
        {
            "name": "log",
            "description": "Read journal entries after a position, in order.",
            "inputSchema": object(json!({
                "after": {"type": "integer", "minimum": 0},
                "limit": {"type": "integer", "minimum": 1}
            }), &[]),
        },
    ])
}
