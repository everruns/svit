#![deny(missing_docs)]
//! Headless command line for running and inspecting Svit processes.
//!
//! Every command prints JSON, one value per line, so a person, a script, or a
//! coding agent can drive a Svit process without a terminal UI. Instances live
//! under a project-local home (`.svit/` by default, `SVIT_HOME` or `--home` to
//! override); each instance owns one local Turso store.
//!
//! Decision: the binary is a thin client of the public `svit` API. It holds no
//! state between invocations other than the instance store, so any surface
//! (this CLI, a daemon, a web inspector) sees the same committed process.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value as Json, json};
use svit::{
    DurableProcess, Error, JOURNAL_PAGE, JournalEntry, JournalRecord, Message, MessageRole, Mount,
    Ports, Process, Reasoner, Recorder, Recording, Replay, ReqwestHttpTransport, Svit,
    TursoProcessStore, Value,
};

/// Default model for `send` when `--model` is not given.
pub const DEFAULT_MODEL: &str = "gpt-6.1-terra";
const DEFAULT_INSTANCE: &str = "default";
const DEFAULT_TURN_TIMEOUT_SECS: u64 = 600;

/// Usage text printed by `svit help`.
pub const USAGE: &str = "\
usage: svit [--home <dir>] [--instance <id>] <command> [args]

commands:
  send <text>          commit a user message, run the turn, stream JSON lines
      [--model <id>] [--grant http|llm|spawn]... [--instructions <text>]
      [--mount <name>=<path>] [--mount-rw <name>=<path>]
      [--max-iterations <n>] [--timeout <seconds>]
      [--record <file>]    save model and HTTP responses for offline replay
      [--replay <file>]    answer from a recording; no network or API key
  log                  print journal entries in order [--after <pos>] [--limit <n>]
  ls [path]            list child names (default /)
  read <path>          print one committed value
  stat <path>          print node facts
  write <path> <json>  commit one value
  rm <path>            remove one value
  exec <path> [json]   run a /lib script activation
  snapshot             print the canonical process snapshot
  instances            list instances under the home
  help                 print this text";

type ReasonerFactory = dyn Fn(&str) -> Result<Reasoner, String> + Send + Sync;

/// Host-owned configuration: where instances live and how to build a model.
///
/// The reasoner factory is host authority, kept outside parsed arguments so
/// tests and simulators can supply a scripted model without credentials.
#[derive(Clone)]
pub struct Host {
    home: PathBuf,
    reasoner: Option<Arc<ReasonerFactory>>,
}

impl Host {
    /// Uses `SVIT_HOME`, or `.svit` in the current directory.
    pub fn from_env() -> Result<Self, String> {
        let home = match std::env::var_os("SVIT_HOME") {
            Some(path) => PathBuf::from(path),
            None => std::env::current_dir()
                .map_err(|error| error.to_string())?
                .join(".svit"),
        };
        Ok(Self::new(home))
    }

    /// Uses an explicit home directory.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            reasoner: None,
        }
    }

    /// Supplies the factory that turns a model ID into a reasoner.
    pub fn with_reasoner(
        mut self,
        factory: impl Fn(&str) -> Result<Reasoner, String> + Send + Sync + 'static,
    ) -> Self {
        self.reasoner = Some(Arc::new(factory));
        self
    }
}

#[derive(Default)]
struct Options {
    home: Option<PathBuf>,
    instance: Option<String>,
    model: Option<String>,
    grants: Vec<String>,
    instructions: Option<String>,
    mounts: Vec<(String, PathBuf, bool)>,
    max_iterations: Option<usize>,
    timeout: Option<u64>,
    after: Option<u64>,
    limit: Option<usize>,
    record: Option<PathBuf>,
    replay: Option<PathBuf>,
    positional: Vec<String>,
}

/// Runs one command and writes its JSON lines to `out`.
pub async fn run(
    args: Vec<String>,
    host: &Host,
    out: &mut dyn std::io::Write,
) -> Result<(), String> {
    let options = parse(args)?;
    let home = options.home.clone().unwrap_or_else(|| host.home.clone());
    let instance = options
        .instance
        .clone()
        .unwrap_or_else(|| DEFAULT_INSTANCE.to_owned());
    let Some((command, rest)) = options.positional.split_first() else {
        writeln!(out, "{USAGE}").map_err(io)?;
        return Ok(());
    };
    match (command.as_str(), rest) {
        ("help", _) => writeln!(out, "{USAGE}").map_err(io),
        ("instances", []) => instances(&home, out),
        ("send", [text]) => send(&home, &instance, text, &options, host, out).await,
        ("log", []) => log(&home, &instance, &options, out).await,
        ("ls", []) => ls(&home, &instance, "/", out).await,
        ("ls", [path]) => ls(&home, &instance, path, out).await,
        ("read", [path]) => {
            let process = open(&home, &instance, &options, false).await?;
            emit(
                out,
                json!({
                    "path": path,
                    "version": process.version(),
                    "value": process.read(path).map_err(text)?.map(|value| value.to_json()),
                }),
            )
        }
        ("stat", [path]) => {
            let process = open(&home, &instance, &options, false).await?;
            emit(
                out,
                json!({
                    "path": path,
                    "stat": process.stat(path).map_err(text)?.map(|value| value.to_json()),
                }),
            )
        }
        ("write", [path, value]) => {
            let value = parse_value(value)?;
            let mut process = open(&home, &instance, &options, true).await?;
            let change = process.write(path, value).await.map_err(text)?;
            emit(out, change_json(change.version(), change.paths()))
        }
        ("rm", [path]) => {
            let mut process = open(&home, &instance, &options, false).await?;
            let change = process.remove(path).await.map_err(text)?;
            emit(out, change_json(change.version(), change.paths()))
        }
        ("exec", [path]) => exec(&home, &instance, path, "null", &options, out).await,
        ("exec", [path, input]) => exec(&home, &instance, path, input, &options, out).await,
        ("snapshot", []) => {
            let process = open(&home, &instance, &options, false).await?;
            let bytes = process.process_projection().snapshot().map_err(text)?;
            out.write_all(&bytes).map_err(io)?;
            writeln!(out).map_err(io)
        }
        _ => Err(format!("unknown command or arguments: {command}\n{USAGE}")),
    }
}

fn parse(args: Vec<String>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |flag: &str| {
            args.next()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match arg.as_str() {
            "--home" => options.home = Some(PathBuf::from(value("--home")?)),
            "--instance" | "-i" => options.instance = Some(value("--instance")?),
            "--model" => options.model = Some(value("--model")?),
            "--grant" => options.grants.push(value("--grant")?),
            "--instructions" => options.instructions = Some(value("--instructions")?),
            "--record" => options.record = Some(PathBuf::from(value("--record")?)),
            "--replay" => options.replay = Some(PathBuf::from(value("--replay")?)),
            "--mount" | "--mount-rw" => {
                let spec = value(&arg)?;
                let (name, path) = spec
                    .split_once('=')
                    .ok_or_else(|| format!("{arg} expects <name>=<path>"))?;
                options
                    .mounts
                    .push((name.to_owned(), PathBuf::from(path), arg == "--mount-rw"));
            }
            "--max-iterations" => {
                options.max_iterations = Some(
                    value("--max-iterations")?
                        .parse()
                        .map_err(|_| "--max-iterations expects a number")?,
                );
            }
            "--timeout" => {
                options.timeout = Some(
                    value("--timeout")?
                        .parse()
                        .map_err(|_| "--timeout expects seconds")?,
                );
            }
            "--after" => {
                options.after = Some(
                    value("--after")?
                        .parse()
                        .map_err(|_| "--after expects a journal position")?,
                );
            }
            "--limit" => {
                options.limit = Some(
                    value("--limit")?
                        .parse()
                        .map_err(|_| "--limit expects a number")?,
                );
            }
            "--" => options.positional.extend(args.by_ref()),
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
            _ => options.positional.push(arg),
        }
    }
    Ok(options)
}

/// Maps an instance ID to its process address and store path.
fn instance_paths(home: &Path, instance: &str) -> Result<(String, PathBuf), String> {
    let valid = !instance.is_empty()
        && instance.len() <= 64
        && instance
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && instance.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        });
    if !valid {
        return Err("instance ID must be 1-64 lowercase letters, digits, '-' or '_', starting with a letter or digit".into());
    }
    Ok((
        format!("svit://local/cli/{instance}"),
        home.join("instances").join(instance).join("svit.db"),
    ))
}

async fn open(
    home: &Path,
    instance: &str,
    options: &Options,
    create: bool,
) -> Result<DurableProcess, String> {
    let (address, database) = instance_paths(home, instance)?;
    let exists = database.try_exists().map_err(|error| error.to_string())?;
    if !exists && !create {
        return Err(format!(
            "instance {instance} does not exist under {}",
            home.display()
        ));
    }
    if let Some(parent) = database.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mounts = mounts(options)?;
    let store = TursoProcessStore::open(&database).await.map_err(text)?;
    let mut process = match store.resume(&address).await {
        Ok(process) => process,
        Err(Error::PersistenceNotFound(_)) if !exists => {
            let mut builder = Process::builder(&address).map_err(text)?;
            for (name, mount) in &mounts {
                builder = builder.mount(name.clone(), mount.clone());
            }
            return store
                .create(builder.build().map_err(text)?)
                .await
                .map_err(text);
        }
        Err(error) => return Err(error.to_string()),
    };
    for (name, mount) in mounts {
        process.attach_mount(name, mount).map_err(text)?;
    }
    Ok(process)
}

fn mounts(options: &Options) -> Result<Vec<(String, Mount)>, String> {
    options
        .mounts
        .iter()
        .map(|(name, path, writable)| {
            let mount = if *writable {
                Mount::writable_folder(path)
            } else {
                Mount::folder(path)
            };
            mount
                .map(|mount| (name.clone(), mount))
                .map_err(|error| format!("{name}: {error}"))
        })
        .collect()
}

fn instances(home: &Path, out: &mut dyn std::io::Write) -> Result<(), String> {
    let dir = home.join("instances");
    let mut names = Vec::new();
    if dir.is_dir() {
        for entry in std::fs::read_dir(&dir).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            if entry.path().join("svit.db").is_file() {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    emit(
        out,
        json!({"home": home.display().to_string(), "instances": names}),
    )
}

async fn ls(
    home: &Path,
    instance: &str,
    path: &str,
    out: &mut dyn std::io::Write,
) -> Result<(), String> {
    let process = open(home, instance, &Options::default(), false).await?;
    let entries = process.process_projection().discover(path).map_err(text)?;
    emit(out, json!({"path": path, "entries": entries}))
}

async fn exec(
    home: &Path,
    instance: &str,
    path: &str,
    input: &str,
    options: &Options,
    out: &mut dyn std::io::Write,
) -> Result<(), String> {
    let input = parse_value(input)?;
    let mut process = open(home, instance, options, false).await?;
    let activation = process.exec(path, input).await.map_err(text)?;
    emit(
        out,
        json!({
            "output": activation.output.to_json(),
            "version": activation.version,
            "changed": activation.changed,
            "logs": activation.logs.iter().map(|log| json!({
                "message": log.message,
                "fields": log.fields.to_json(),
            })).collect::<Vec<_>>(),
        }),
    )
}

async fn send(
    home: &Path,
    instance: &str,
    message: &str,
    options: &Options,
    host: &Host,
    out: &mut dyn std::io::Write,
) -> Result<(), String> {
    let world = World::new(options, host)?;
    let reasoner = world.reasoner()?;
    let ports = grants(&options.grants, &reasoner, &world)?;
    let process = open(home, instance, options, true).await?;
    let pending = match process.read("/inbox").map_err(text)? {
        Some(Value::Array(items)) => items.len(),
        _ => 0,
    };
    let mut builder = Svit::persisted(process)
        .map_err(text)?
        .reasoner(reasoner)
        .ports(ports);
    if let Some(instructions) = &options.instructions {
        builder = builder.instructions(instructions.clone());
    }
    if let Some(max) = options.max_iterations {
        builder = builder.max_iterations(max);
    }
    let mut svit = builder.build().await.map_err(text)?;
    let mut journal = svit.journal_tail().await.map_err(text)?;
    let inbox = svit.inbox();
    svit.start().map_err(text)?;
    inbox
        .send(Message::user(message.to_owned()))
        .await
        .map_err(text)?;

    // A message left queued by an interrupted earlier run is answered first,
    // so follow the journal through every turn up to and including this one.
    let mut remaining = pending + 1;
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(options.timeout.unwrap_or(DEFAULT_TURN_TIMEOUT_SECS));
    let mut reply: Option<Message> = None;
    let mut failure = None;
    while remaining > 0 {
        let entry = match tokio::time::timeout_at(deadline, journal.next()).await {
            Ok(Ok(Some(entry))) => entry,
            Ok(Ok(None)) => {
                failure = Some("the process loop stopped before the turn finished".to_owned());
                break;
            }
            Ok(Err(error)) => {
                failure = Some(error.to_string());
                break;
            }
            Err(_) => {
                failure = Some("timed out waiting for the turn to finish".to_owned());
                break;
            }
        };
        if let Some(message) = entry.message()
            && message.role == MessageRole::Agent
        {
            reply = Some(message);
        }
        emit_entry(out, &entry)?;
        if entry.completes_turn() {
            remaining -= 1;
            if let Some(reply) = reply.take() {
                emit(
                    out,
                    json!({
                        "type": "reply",
                        "position": entry.position,
                        "text": reply.text().unwrap_or_default(),
                    }),
                )?;
            }
        }
    }
    drop(inbox);
    let stopped = svit.block().await;
    let failure = failure.or(world.finish(out)?.err());
    if let Some(error) = failure {
        emit(out, json!({"type": "failed", "error": error}))?;
        return Err(error);
    }
    stopped.map_err(text)
}

async fn log(
    home: &Path,
    instance: &str,
    options: &Options,
    out: &mut dyn std::io::Write,
) -> Result<(), String> {
    let process = open(home, instance, options, false).await?;
    let mut after = options.after.unwrap_or(0);
    let mut remaining = options.limit.unwrap_or(usize::MAX);
    while remaining > 0 {
        let page = process
            .read_journal(after, remaining.min(JOURNAL_PAGE))
            .await
            .map_err(text)?;
        let Some(last) = page.last() else { break };
        after = last.position;
        remaining = remaining.saturating_sub(page.len());
        for entry in &page {
            emit_entry(out, entry)?;
        }
    }
    Ok(())
}

/// Prints one journal entry as one JSON line.
///
/// Commits carry their version and touched paths. Events carry their
/// canonical type and, when they hold a conversation message, its projection.
fn emit_entry(out: &mut dyn std::io::Write, entry: &JournalEntry) -> Result<(), String> {
    let line = match &entry.record {
        JournalRecord::Commit(change) => json!({
            "position": entry.position,
            "type": "commit",
            "version": change.version(),
            "paths": change.paths(),
        }),
        JournalRecord::Event(event) => {
            let mut line = json!({
                "position": entry.position,
                "type": "event",
                "event": event.event_type,
            });
            if let Some(message) = entry.message() {
                line["message"] = message_json(&message);
            }
            line
        }
        _ => json!({"position": entry.position, "type": "reclaimed"}),
    };
    emit(out, line)
}

/// Where a turn's model and HTTP responses come from.
enum World {
    Live(Reasoner),
    Record(Reasoner, Recorder, PathBuf),
    Replay(Replay),
}

impl World {
    fn new(options: &Options, host: &Host) -> Result<Self, String> {
        let live = || -> Result<Reasoner, String> {
            let factory = host
                .reasoner
                .as_ref()
                .ok_or("this host has no model configured")?;
            factory(options.model.as_deref().unwrap_or(DEFAULT_MODEL))
        };
        match (&options.record, &options.replay) {
            (Some(_), Some(_)) => Err("--record and --replay cannot be combined".into()),
            (Some(path), None) => Ok(Self::Record(live()?, Recorder::new(), path.clone())),
            (None, Some(path)) => {
                let json = std::fs::read_to_string(path)
                    .map_err(|error| format!("cannot read recording: {error}"))?;
                Ok(Self::Replay(Replay::new(
                    Recording::from_json(&json).map_err(text)?,
                )))
            }
            (None, None) => Ok(Self::Live(live()?)),
        }
    }

    fn reasoner(&self) -> Result<Reasoner, String> {
        match self {
            Self::Live(reasoner) => Ok(reasoner.clone()),
            Self::Record(reasoner, recorder, _) => Ok(recorder.reasoner(reasoner.clone())),
            Self::Replay(replay) => replay.reasoner().map_err(text),
        }
    }

    fn http(&self, ports: Ports) -> Result<Ports, String> {
        let live = || ReqwestHttpTransport::new().map_err(text);
        Ok(match self {
            Self::Live(_) => ports.http_unrestricted(live()?),
            Self::Record(_, recorder, _) => ports.http_unrestricted(recorder.http(live()?)),
            Self::Replay(replay) => ports.http_unrestricted(replay.http()),
        })
    }

    /// Saves a recording or checks a replay once the run ended.
    fn finish(&self, out: &mut dyn std::io::Write) -> Result<Result<(), String>, String> {
        match self {
            Self::Live(_) => Ok(Ok(())),
            Self::Record(_, recorder, path) => {
                let recording = recorder.recording();
                std::fs::write(path, recording.to_json())
                    .map_err(|error| format!("cannot write recording: {error}"))?;
                let (model, http) = recording.len();
                emit(
                    out,
                    json!({"type": "recorded", "model_calls": model, "http_calls": http}),
                )?;
                Ok(Ok(()))
            }
            Self::Replay(replay) => {
                let result = replay.finish();
                emit(
                    out,
                    json!({
                        "type": "replayed",
                        "matched": result.is_ok(),
                        "error": result.as_ref().err().map(ToString::to_string),
                    }),
                )?;
                Ok(result.map_err(text))
            }
        }
    }
}

/// Builds the explicit port grants. Svit grants nothing by default.
fn grants(names: &[String], reasoner: &Reasoner, world: &World) -> Result<Ports, String> {
    let mut ports = Ports::new();
    for name in names {
        ports = match name.as_str() {
            "http" => world.http(ports)?,
            "llm" => ports.llm(reasoner.clone()),
            "spawn" => ports.spawn(reasoner.clone()),
            other => {
                return Err(format!(
                    "unknown grant {other}; expected http, llm, or spawn"
                ));
            }
        };
    }
    Ok(ports)
}

fn message_json(message: &Message) -> Json {
    serde_json::to_value(message).unwrap_or(Json::Null)
}

fn change_json(version: u64, paths: &[String]) -> Json {
    json!({"version": version, "paths": paths})
}

fn parse_value(source: &str) -> Result<Value, String> {
    let json: Json =
        serde_json::from_str(source).map_err(|error| format!("invalid JSON value: {error}"))?;
    Value::from_json(json).map_err(text)
}

fn emit(out: &mut dyn std::io::Write, value: Json) -> Result<(), String> {
    writeln!(out, "{value}").map_err(io)?;
    out.flush().map_err(io)
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn io(error: std::io::Error) -> String {
    error.to_string()
}
