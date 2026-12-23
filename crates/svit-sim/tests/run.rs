//! A simulation drives a fresh Svit process through a conversation.

use everruns_test_support::{
    LLMSIM_MODEL_ID, LlmSimConfig, SimToolCall, SimTurn, llm_sim_provider,
};
use serde_json::json;
use svit::{Reasoner, Recorder, Replay};
use svit_sim::{Grade, JsonWorld, ModelUser, Scenario, ScriptedUser, UserBrief, run};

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
