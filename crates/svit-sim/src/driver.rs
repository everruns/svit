//! Drivers decide what the agent does with each user message.
//!
//! Decision: the process, the world, the user, and the grading stay fixed
//! while the driver varies, so one scenario compares two ways of running an
//! agent. [`Everruns`] is Svit's reason/act loop. [`LispLoop`] runs the whole
//! loop as a Svit Lisp program in `/lib/agent-loop` that calls the model
//! through the `llm` port and the world through its ports, so an agent loop
//! is ordinary process state that can be read, changed, and forked.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value as Json, json};
use svit::{Message, MessageRole, Port, Ports, Reasoner, Svit, SvitError, Value};

use crate::{Failure, Scenario, Turn};

/// Runs the agent side of a simulation.
#[async_trait]
pub trait Driver: Send {
    /// Short name reported in [`crate::Run::driver`].
    fn name(&self) -> &str;

    /// Starts a fresh process at the scenario's address with the world's
    /// ports.
    async fn start(&mut self, scenario: &Scenario, ports: Ports) -> Result<(), Failure>;

    /// Returns the agent's reply. The last turn of `conversation` is the
    /// user's new message.
    async fn reply(&mut self, conversation: &[Turn]) -> Result<String, Failure>;

    /// Stops the agent and returns how many tool results its loop produced.
    async fn finish(&mut self) -> usize;
}

fn infra(error: impl std::fmt::Display) -> Failure {
    Failure::infra(error.to_string())
}

/// Svit's own reason/act loop (Everruns), fed through the inbox.
pub struct Everruns {
    reasoner: Reasoner,
    running: Option<(Svit, svit::Inbox, svit::Journal)>,
    timeout: Duration,
}

impl Everruns {
    /// A driver over `reasoner`.
    pub fn new(reasoner: Reasoner) -> Self {
        Self {
            reasoner,
            running: None,
            timeout: Duration::from_secs(900),
        }
    }
}

#[async_trait]
impl Driver for Everruns {
    fn name(&self) -> &str {
        "everruns"
    }

    async fn start(&mut self, scenario: &Scenario, ports: Ports) -> Result<(), Failure> {
        let mut svit = Svit::builder(scenario.address.clone())
            .map_err(infra)?
            .instructions(scenario.instructions.clone())
            .reasoner(self.reasoner.clone())
            .max_iterations(scenario.max_iterations)
            .ports(ports)
            .build()
            .await
            .map_err(infra)?;
        let inbox = svit.inbox();
        let journal = svit.journal();
        svit.start().map_err(infra)?;
        self.timeout = scenario.turn_timeout;
        self.running = Some((svit, inbox, journal));
        Ok(())
    }

    async fn reply(&mut self, conversation: &[Turn]) -> Result<String, Failure> {
        let Some((_, inbox, journal)) = &mut self.running else {
            return Err(Failure::infra("driver not started"));
        };
        let text = conversation.last().map(|turn| turn.text.clone());
        inbox
            .send(Message::user(text.unwrap_or_default()))
            .await
            .map_err(|error| Failure::agent(format!("inbox rejected message: {error}")))?;
        match tokio::time::timeout(self.timeout, journal.next_reply()).await {
            Ok(Ok(Some(message))) => Ok(message.text().unwrap_or_default().to_owned()),
            Ok(Ok(None)) => Err(Failure::agent("agent stopped before replying")),
            Ok(Err(SvitError::LoopFailed(diagnostic))) => Err(Failure::agent(diagnostic)),
            Ok(Err(error)) => Err(Failure::agent(format!("journal failed: {error}"))),
            Err(_) => Err(Failure::agent(format!(
                "agent did not reply within {}s",
                self.timeout.as_secs()
            ))),
        }
    }

    async fn finish(&mut self) -> usize {
        let Some((mut svit, inbox, _)) = self.running.take() else {
            return 0;
        };
        drop(inbox);
        match tokio::time::timeout(Duration::from_secs(60), svit.block()).await {
            Ok(Ok(())) => svit
                .messages()
                .map(|messages| {
                    messages
                        .iter()
                        .filter(|message| message.role == MessageRole::ToolResult)
                        .count()
                })
                .unwrap_or(0),
            _ => 0,
        }
    }
}

/// The default `/lib/agent-loop`: ask the model for one JSON decision, call
/// the port it names, append the result, and repeat until it replies or the
/// step budget runs out.
pub const DEFAULT_LISP_LOOP: &str = r#"
(define (decide context)
  (json-parse (port-call "llm" (value-map "prompt" context))))

(define (step context remaining steps)
  (let ((decision (decide context)))
    (if (map-has? decision "reply")
        (value-map "reply" (map-get decision "reply") "steps" steps)
        (if (<= remaining 0)
            (value-map "reply" "I could not finish within my step budget." "steps" steps)
            (let ((result (port-call (map-get decision "call") (map-get decision "input"))))
              (step
                (concat context "\nCALL " (json-stringify decision) "\nRESULT " (json-stringify result))
                (- remaining 1)
                (+ steps 1)))))))

(define (main input)
  (step
    (concat
      (map-get input "instructions")
      "\n\nYou act only through these ports (name -> manual):\n"
      (json-stringify (map-get input "ports"))
      "\n\nConversation so far:\n"
      (json-stringify (map-get input "conversation"))
      "\n\nAnswer with exactly one JSON object and nothing else, no code fence: "
      "{\"call\": <port name>, \"input\": <port input>} to use a port, or "
      "{\"reply\": <text>} to answer the user. Port results follow as RESULT lines.")
    (map-get input "max_steps")
    0))
"#;

/// The agent loop as a Svit Lisp program in `/lib/agent-loop`.
///
/// Each user message runs one activation of the loop with the instructions,
/// the conversation, the port manuals, and a step budget. The model is
/// reached only through the `llm` port, so the loop sees the same recorded
/// or replayed provider as any other driver. An activation commits nothing
/// unless the loop writes state, and a failure rolls back like any script.
pub struct LispLoop {
    reasoner: Reasoner,
    model: Option<Box<dyn Port>>,
    source: String,
    running: Option<Svit>,
    instructions: String,
    max_steps: usize,
    steps: usize,
}

impl LispLoop {
    /// A driver running [`DEFAULT_LISP_LOOP`] over `reasoner`.
    pub fn new(reasoner: Reasoner) -> Self {
        Self {
            reasoner,
            model: None,
            source: DEFAULT_LISP_LOOP.to_owned(),
            running: None,
            instructions: String::new(),
            max_steps: 0,
            steps: 0,
        }
    }

    /// Replaces the loop program. `main` receives `instructions`,
    /// `conversation`, `ports`, and `max_steps`, and returns
    /// `{"reply": text, "steps": n}`.
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }

    /// Serves the loop's `llm` port with `port` instead of the reasoner,
    /// for one run: a scripted policy in tests, or any other model host.
    pub fn model_port(mut self, port: Box<dyn Port>) -> Self {
        self.model = Some(port);
        self
    }
}

#[async_trait]
impl Driver for LispLoop {
    fn name(&self) -> &str {
        "lisp"
    }

    async fn start(&mut self, scenario: &Scenario, ports: Ports) -> Result<(), Failure> {
        let mut svit = Svit::builder(scenario.address.clone())
            .map_err(infra)?
            .reasoner(self.reasoner.clone())
            .ports(match self.model.take() {
                Some(port) => ports.port("llm", port),
                None => ports.llm(self.reasoner.clone()),
            })
            .build()
            .await
            .map_err(infra)?;
        let script = Value::from_json(json!({
            "source": self.source,
            "documentation": "Agent loop: one JSON decision per model call until a reply.",
        }))
        .map_err(infra)?;
        svit.write("/lib/agent-loop", script).await.map_err(infra)?;
        self.instructions = scenario.instructions.clone();
        self.max_steps = scenario.max_iterations;
        self.running = Some(svit);
        Ok(())
    }

    async fn reply(&mut self, conversation: &[Turn]) -> Result<String, Failure> {
        let Some(svit) = &mut self.running else {
            return Err(Failure::infra("driver not started"));
        };
        let ports: Json = svit
            .read("/ports")
            .map_err(infra)?
            .map(|value| value.to_json())
            .unwrap_or(Json::Null);
        let input = Value::from_json(json!({
            "instructions": self.instructions,
            "conversation": conversation,
            "ports": ports,
            "max_steps": self.max_steps,
        }))
        .map_err(infra)?;
        let activation = svit
            .exec("/lib/agent-loop", input)
            .await
            .map_err(|error| Failure::agent(format!("agent loop failed: {error}")))?;
        let output = activation.output.to_json();
        self.steps += output["steps"].as_u64().unwrap_or(0) as usize;
        output["reply"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| Failure::agent("agent loop returned no reply"))
    }

    async fn finish(&mut self) -> usize {
        self.running = None;
        self.steps
    }
}
