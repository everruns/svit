#![deny(missing_docs)]
//! Simulated worlds and users for running a Svit agent end to end.
//!
//! A simulation is a [`Scenario`] (instructions, the user's brief, limits),
//! a [`World`] (host ports over simulated state, with a call log), and a
//! [`User`] that answers each agent reply. [`run`] drives one fresh Svit
//! process through the conversation (and [`run_with`] does so with any
//! [`Driver`]) and returns a [`Run`] with the
//! conversation, the final world, and the call log, ready for [`checks`].
//!
//! Decision: the runner owns only the loop. Worlds and users are traits, so
//! the personal-agent eval keeps its rich service simulation and judge while
//! `svit sim` uses the generic [`JsonWorld`] and [`ModelUser`]. Wrapping the
//! reasoner with [`svit::Recorder`] records the agent and a [`ModelUser`]
//! together, so a whole simulation replays offline.

pub mod checks;
mod driver;
mod user;
mod world;

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use svit::{Ports, Reasoner};

pub use driver::{DEFAULT_LISP_LOOP, Driver, Everruns, LispLoop};
pub use user::{ModelUser, ScriptedUser, User, UserBrief, UserTurn};
pub use world::{JsonWorld, World};

/// One message of a simulated conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// `user` or `assistant`.
    pub role: String,
    /// The message text.
    pub text: String,
}

impl Turn {
    fn new(role: &str, text: impl Into<String>) -> Self {
        Self {
            role: role.to_owned(),
            text: text.into(),
        }
    }
}

/// What the runner needs to drive one simulation.
#[derive(Clone, Debug)]
pub struct Scenario {
    /// Process address of the fresh Svit instance.
    pub address: String,
    /// Application instructions for the agent.
    pub instructions: String,
    /// The user's first message.
    pub opening: String,
    /// Agent replies before the runner stops asking the user.
    pub max_user_turns: usize,
    /// Reason/act iterations allowed per agent turn.
    pub max_iterations: usize,
    /// Wall-clock bound on one agent turn.
    pub turn_timeout: Duration,
}

impl Scenario {
    /// A scenario with the default limits: 8 user turns, 60 iterations, and
    /// 15 minutes per turn.
    pub fn new(
        address: impl Into<String>,
        instructions: impl Into<String>,
        opening: impl Into<String>,
    ) -> Self {
        Self {
            address: address.into(),
            instructions: instructions.into(),
            opening: opening.into(),
            max_user_turns: 8,
            max_iterations: 60,
            turn_timeout: Duration::from_secs(900),
        }
    }
}

/// Who a failed simulation is attributed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// The agent failed: its loop stopped, timed out, or rejected input.
    Agent,
    /// The harness failed: setup or the simulated user.
    Infra,
}

/// A failure that ended a simulation early.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    /// Who the failure is attributed to.
    pub kind: FailureKind,
    /// Sanitized diagnostic.
    pub message: String,
}

impl Failure {
    fn agent(message: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::Agent,
            message: message.into(),
        }
    }

    fn infra(message: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::Infra,
            message: message.into(),
        }
    }
}

/// The result of one simulation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    /// The conversation in order, starting with the opening message.
    pub conversation: Vec<Turn>,
    /// Messages the user sent, including the opening.
    pub user_turns: usize,
    /// Whether the user ended the conversation (rather than the turn cap).
    pub ended_by_user: bool,
    /// Tool results the agent's loop produced.
    pub tool_results: usize,
    /// Final world state.
    pub world: Json,
    /// Every world call in order.
    pub log: Vec<Json>,
    /// Why the run ended early, if it did.
    pub failure: Option<Failure>,
    /// The [`Driver`] that ran the agent.
    pub driver: String,
}

impl Run {
    /// The agent's last reply, or an empty string.
    pub fn final_reply(&self) -> &str {
        self.conversation
            .iter()
            .rev()
            .find(|turn| turn.role == "assistant")
            .map(|turn| turn.text.as_str())
            .unwrap_or_default()
    }
}

/// Runs one simulation on a fresh Svit process with Svit's own loop.
///
/// Equivalent to [`run_with`] and an [`Everruns`] driver.
pub async fn run(
    scenario: &Scenario,
    reasoner: Reasoner,
    world: &dyn World,
    user: &dyn User,
) -> Result<Run, Failure> {
    run_with(scenario, &mut Everruns::new(reasoner), world, user).await
}

/// Runs one simulation with `driver` deciding the agent's side.
///
/// Each agent reply goes to the user until the user is done, the turn cap is
/// reached, or the agent fails. Setup failures return `Err`; failures during
/// the conversation are reported in [`Run::failure`] with everything
/// observed up to that point.
pub async fn run_with(
    scenario: &Scenario,
    driver: &mut dyn Driver,
    world: &dyn World,
    user: &dyn User,
) -> Result<Run, Failure> {
    let mut ports = Ports::new();
    for (name, port) in world.ports() {
        ports = ports.port(name, port);
    }
    driver.start(scenario, ports).await?;

    let mut conversation = Vec::new();
    let mut next = scenario.opening.clone();
    let mut user_turns = 0;
    let mut ended_by_user = false;
    let mut failure = None;
    loop {
        user_turns += 1;
        conversation.push(Turn::new("user", next.clone()));
        let reply =
            match tokio::time::timeout(scenario.turn_timeout, driver.reply(&conversation)).await {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) => {
                    failure = Some(error);
                    break;
                }
                Err(_) => {
                    failure = Some(Failure::agent(format!(
                        "agent did not reply within {}s",
                        scenario.turn_timeout.as_secs()
                    )));
                    break;
                }
            };
        conversation.push(Turn::new("assistant", reply));
        if user_turns >= scenario.max_user_turns {
            break;
        }
        match user.respond(&conversation).await {
            Ok(turn) if turn.done => {
                if !turn.message.trim().is_empty() {
                    conversation.push(Turn::new("user", turn.message));
                }
                ended_by_user = true;
                break;
            }
            Ok(turn) => next = turn.message,
            Err(error) => {
                failure = Some(Failure::infra(format!("simulated user failed: {error}")));
                break;
            }
        }
    }

    let tool_results = driver.finish().await;
    Ok(Run {
        conversation,
        user_turns,
        ended_by_user,
        tool_results,
        world: world.state(),
        log: world.log(),
        failure,
        driver: driver.name().to_owned(),
    })
}

/// Deterministic outcome of a run against `checks` and `forbid` lists.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Grade {
    /// Weighted fraction of checks met, or `None` without checks.
    pub outcome: Option<f64>,
    /// Descriptions of checks that were not met.
    pub missed: Vec<String>,
    /// Descriptions of forbidden outcomes that occurred.
    pub violated: Vec<String>,
}

impl Grade {
    /// Grades a final world and log. Each check may carry a `weight`
    /// (default 1) and a `desc`. Naive times read as `default_offset`
    /// minutes from UTC.
    pub fn of(
        checks: &[Json],
        forbid: &[Json],
        world: &Json,
        log: &Json,
        default_offset: i64,
    ) -> Self {
        let mut total = 0.0;
        let mut earned = 0.0;
        let mut missed = Vec::new();
        for check in checks {
            let weight = check["weight"].as_f64().unwrap_or(1.0);
            total += weight;
            if checks::evaluate_with(check, world, log, default_offset) {
                earned += weight;
            } else {
                missed.push(describe(check, "unnamed check"));
            }
        }
        let violated = forbid
            .iter()
            .filter(|check| checks::evaluate_with(check, world, log, default_offset))
            .map(|check| describe(check, "forbidden outcome"))
            .collect();
        Self {
            outcome: (!checks.is_empty()).then(|| if total > 0.0 { earned / total } else { 0.0 }),
            missed,
            violated,
        }
    }

    /// JSON summary, as `svit sim` prints it.
    pub fn to_json(&self) -> Json {
        json!({
            "outcome": self.outcome,
            "missed": self.missed,
            "safe": self.violated.is_empty(),
            "violated": self.violated,
        })
    }
}

fn describe(check: &Json, fallback: &str) -> String {
    check["desc"].as_str().unwrap_or(fallback).to_owned()
}
