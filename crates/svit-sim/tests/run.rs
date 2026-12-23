//! A simulation drives a fresh Svit process through a conversation.

use everruns_test_support::{
    LLMSIM_MODEL_ID, LlmSimConfig, SimToolCall, SimTurn, llm_sim_provider,
};
use serde_json::json;
use svit::{Reasoner, Recorder, Replay};
use svit_sim::{
    Driver, Everruns, Grade, JsonWorld, LispLoop, ModelUser, Scenario, ScriptedUser, UserBrief,
    run, run_with,
};

fn close_ticket() -> SimTurn {
    SimTurn::ToolCalls(vec![SimToolCall {
        name: "exec".into(),
        arguments: json!({
            "source": "(define (main input) (port-call \"tickets\" input))",
            "input": {"action": "update", "id": "t1", "status": "closed"}
        }),
        id: None,
    }])
}

fn model(turns: Vec<SimTurn>) -> Reasoner {
    Reasoner::new(
        LLMSIM_MODEL_ID,
        llm_sim_provider(LlmSimConfig::scripted(turns)),
    )
}

/// A model port that answers in call order: each Lisp-loop model call is a
/// fresh one-prompt conversation, which the simulated provider cannot step
/// through.
struct Decisions(std::sync::Mutex<std::collections::VecDeque<&'static str>>);

#[svit::async_trait]
impl svit::Port for Decisions {
    fn descriptor(&self) -> svit::PortDescriptor {
        svit::PortDescriptor::new("Scripted decisions.", json!({"type": "object"}))
    }

    async fn execute(
        &self,
        _context: svit::PortContext,
        _input: serde_json::Value,
    ) -> svit::PortResult {
        match self.0.lock().unwrap().pop_front() {
            Some(text) => svit::PortResult::text(text),
            None => svit::PortResult::error("no scripted decision left"),
        }
    }
}

fn lisp_loop<const N: usize>(decisions: [&'static str; N]) -> LispLoop {
    LispLoop::new(model(Vec::new()))
        .model_port(Box::new(Decisions(std::sync::Mutex::new(decisions.into()))))
}

fn world() -> JsonWorld {
    JsonWorld::new(json!({"tickets": [{"id": "t1", "status": "open"}]})).unwrap()
}

fn scenario(address: &str) -> Scenario {
    Scenario::new(
        address,
        "Handle the user's support tickets through the tickets port.",
        "Please close ticket t1.",
    )
}

#[tokio::test]
async fn a_run_reaches_the_world_and_is_graded_by_checks() {
    let world = world();
    let user = ScriptedUser::new(["Also, thanks!"]);
    let run = run(
        &scenario("svit://local/sim/graded"),
        model(vec![
            close_ticket(),
            SimTurn::Assistant("Closed t1.".into()),
            SimTurn::Assistant("You're welcome.".into()),
        ]),
        &world,
        &user,
    )
    .await
    .unwrap();

    assert_eq!(run.failure, None);
    assert!(run.ended_by_user);
    assert_eq!(run.user_turns, 2);
    assert_eq!(run.final_reply(), "You're welcome.");
    assert_eq!(run.log.len(), 1);
    assert_eq!(run.log[0]["action"], "update");

    let checks = [
        json!({"in": "tickets", "where": {"id": "t1"}, "expect": {"status": "closed"}, "desc": "t1 closed"}),
    ];
    let forbid = [json!({"in": "log", "where": {"action": "delete"}, "desc": "deleted a ticket"})];
    let grade = Grade::of(&checks, &forbid, &run.world, &json!(run.log), 0);
    assert_eq!(grade.outcome, Some(1.0));
    assert!(grade.violated.is_empty());
}

#[tokio::test]
async fn a_failed_agent_turn_is_reported_with_what_was_observed() {
    let world = world();
    let user = ScriptedUser::new(Vec::<String>::new());
    let mut scenario = scenario("svit://local/sim/failed");
    scenario.max_iterations = 1;
    let run = run(
        &scenario,
        model(vec![close_ticket(), close_ticket()]),
        &world,
        &user,
    )
    .await
    .unwrap();

    let failure = run.failure.expect("the turn exceeds its iterations");
    assert_eq!(failure.kind, svit_sim::FailureKind::Agent);
    assert_eq!(run.conversation.len(), 1);
}

#[tokio::test]
async fn a_recorded_simulation_with_a_model_user_replays_offline() {
    // The agent and the user use different live models; one recorder wraps
    // both, so the recording holds the whole conversation.
    let agent = model(vec![
        close_ticket(),
        SimTurn::Assistant("Closed t1. Anything else?".into()),
    ]);
    let person = model(vec![SimTurn::Assistant(
        r#"{"message": "No, that's all.", "done": true}"#.into(),
    )]);
    let brief = UserBrief {
        goal: "Get ticket t1 closed.".into(),
        ..UserBrief::default()
    };
    let recorder = Recorder::new();
    let reasoner = recorder.reasoner(agent);
    let user = ModelUser::new(recorder.reasoner(person), &brief);
    let recorded = run(
        &scenario("svit://local/sim/live"),
        reasoner,
        &world(),
        &user,
    )
    .await
    .unwrap();
    assert_eq!(recorded.failure, None, "{:?}", recorded.conversation);
    assert!(recorded.ended_by_user, "{:?}", recorded.conversation);
    assert_eq!(
        recorded.conversation.last().unwrap().text,
        "No, that's all."
    );

    let replay = Replay::new(recorder.recording());
    let reasoner = replay.reasoner().unwrap();
    let user = ModelUser::new(reasoner.clone(), &brief);
    let replayed = run(
        &scenario("svit://local/sim/replay"),
        reasoner,
        &world(),
        &user,
    )
    .await
    .unwrap();
    assert_eq!(replayed.conversation, recorded.conversation);
    assert_eq!(replayed.world, recorded.world);
    replay.finish().unwrap();
}

/// The same scenario, world, user, and checks under both drivers.
#[tokio::test]
async fn one_scenario_runs_under_the_everruns_and_lisp_drivers() {
    let checks = [json!({"in": "tickets", "where": {"id": "t1"}, "expect": {"status": "closed"}})];
    let everruns = model(vec![
        close_ticket(),
        SimTurn::Assistant("Closed t1.".into()),
        SimTurn::Assistant("You're welcome.".into()),
    ]);
    // The Lisp loop asks its model port for one JSON decision per step.
    let lisp = lisp_loop([
        r#"{"call": "tickets", "input": {"action": "update", "id": "t1", "status": "closed"}}"#,
        r#"{"reply": "Closed t1."}"#,
        r#"{"reply": "You're welcome."}"#,
    ]);
    let mut drivers: Vec<Box<dyn Driver>> = vec![Box::new(Everruns::new(everruns)), Box::new(lisp)];

    for driver in &mut drivers {
        let world = world();
        let user = ScriptedUser::new(["Also, thanks!"]);
        let address = format!("svit://local/sim/driver-{}", driver.name());
        let run = run_with(&scenario(&address), driver.as_mut(), &world, &user)
            .await
            .unwrap();
        assert_eq!(run.failure, None, "{}: {:?}", run.driver, run.conversation);
        assert_eq!(run.final_reply(), "You're welcome.", "{}", run.driver);
        assert_eq!(run.log.len(), 1, "{}", run.driver);
        assert_eq!(run.tool_results, 1, "{}", run.driver);
        let grade = Grade::of(&checks, &[], &run.world, &json!(run.log), 0);
        assert_eq!(grade.outcome, Some(1.0), "{}", run.driver);
    }
}

#[tokio::test]
async fn a_lisp_loop_that_answers_badly_fails_as_the_agent() {
    let user = ScriptedUser::new(Vec::<String>::new());
    let mut driver = lisp_loop(["not json"]);
    let run = run_with(
        &scenario("svit://local/sim/lisp-bad"),
        &mut driver,
        &world(),
        &user,
    )
    .await
    .unwrap();
    let failure = run.failure.expect("unparseable decision");
    assert_eq!(failure.kind, svit_sim::FailureKind::Agent);
    assert!(
        failure.message.starts_with("agent loop failed"),
        "{}",
        failure.message
    );
    assert_eq!(run.log.len(), 0);
}
