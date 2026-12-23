//! End-to-end CLI behavior against a scripted model and a temporary home.

use everruns_test_support::{
    LLMSIM_MODEL_ID, LlmSimConfig, SimToolCall, SimTurn, llm_sim_provider,
};
use serde_json::{Value as Json, json};
use svit::Reasoner;
use svit_cli::{Host, run};

fn host(home: &std::path::Path, turns: Vec<SimTurn>) -> Host {
    Host::new(home).with_reasoner(move |_model| {
        Ok(Reasoner::new(
            LLMSIM_MODEL_ID,
            llm_sim_provider(LlmSimConfig::scripted(turns.clone())),
        ))
    })
}

fn tool_call(name: &str, arguments: Json) -> SimTurn {
    SimTurn::ToolCalls(vec![SimToolCall {
        name: name.into(),
        arguments,
        id: None,
    }])
}

async fn lines(host: &Host, args: &[&str]) -> Result<Vec<Json>, String> {
    let mut out = Vec::new();
    run(
        args.iter().map(|arg| arg.to_string()).collect(),
        host,
        &mut out,
    )
    .await?;
    Ok(String::from_utf8(out)
        .expect("utf-8 output")
        .lines()
        .map(|line| serde_json::from_str(line).expect("every line is JSON"))
        .collect())
}

#[tokio::test]
async fn send_streams_a_turn_and_state_survives_the_invocation() {
    let home = tempfile::tempdir().unwrap();
    let first = host(
        home.path(),
        vec![
            tool_call("write", json!({"path": "/memory/color", "value": "blue"})),
            SimTurn::Assistant("stored blue".into()),
        ],
    );

    let output = lines(&first, &["send", "remember blue"]).await.unwrap();
    let reply = output.last().unwrap();
    assert_eq!(reply["type"], "reply");
    assert_eq!(reply["text"], "stored blue");
    assert!(output.iter().any(|line| {
        line["type"] == "commit"
            && line["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|path| path == "/memory/color")
    }));

    // A separate invocation reopens the same durable instance.
    let read = lines(&first, &["read", "/memory/color"]).await.unwrap();
    assert_eq!(read[0]["value"], "blue");

    let second = host(home.path(), vec![SimTurn::Assistant("still here".into())]);
    let output = lines(&second, &["send", "are you there?"]).await.unwrap();
    assert_eq!(output.last().unwrap()["text"], "still here");

    // The journal keeps both turns in one order, readable without a model.
    let log = lines(&second, &["log"]).await.unwrap();
    assert!(
        log.windows(2)
            .all(|pair| pair[0]["position"].as_u64() < pair[1]["position"].as_u64())
    );
    assert_eq!(
        log.iter()
            .filter(|line| line["event"] == "turn.completed")
            .count(),
        2
    );
    let tail = lines(&second, &["log", "--after", "3", "--limit", "2"])
        .await
        .unwrap();
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0]["position"], 4);

    let instances = lines(&second, &["instances"]).await.unwrap();
    assert_eq!(instances[0]["instances"], json!(["default"]));
}

#[tokio::test]
async fn write_exec_and_inspect_without_a_model() {
    let home = tempfile::tempdir().unwrap();
    let host = Host::new(home.path());

    let script = json!({
        "source": "(define (main input) (* input 2))",
        "documentation": "Doubles a number."
    })
    .to_string();
    let written = lines(&host, &["-i", "lab", "write", "/lib/double", &script])
        .await
        .unwrap();
    assert!(written[0]["version"].as_u64().unwrap() >= 1);

    let activation = lines(&host, &["-i", "lab", "exec", "/lib/double", "21"])
        .await
        .unwrap();
    assert_eq!(activation[0]["output"], 42);

    let listing = lines(&host, &["-i", "lab", "ls", "/lib"]).await.unwrap();
    assert_eq!(listing[0]["entries"], json!(["double"]));

    let snapshot = lines(&host, &["-i", "lab", "snapshot"]).await.unwrap();
    assert!(snapshot[0].is_object());
}

#[tokio::test]
async fn failures_are_errors_not_silent_output() {
    let home = tempfile::tempdir().unwrap();
    let host = Host::new(home.path());

    let missing = lines(&host, &["read", "/memory"]).await.unwrap_err();
    assert!(missing.contains("does not exist"), "{missing}");

    let no_model = lines(&host, &["send", "hi"]).await.unwrap_err();
    assert!(no_model.contains("no model"), "{no_model}");

    let bad_grant = lines(
        &self::host(home.path(), vec![SimTurn::Assistant("x".into())]),
        &["send", "--grant", "shell", "hi"],
    )
    .await
    .unwrap_err();
    assert!(bad_grant.contains("unknown grant"), "{bad_grant}");

    let bad_instance = lines(&host, &["-i", "../escape", "read", "/"])
        .await
        .unwrap_err();
    assert!(bad_instance.contains("instance ID"), "{bad_instance}");
}

#[tokio::test]
async fn a_recorded_send_replays_on_a_fresh_instance_without_a_model() {
    let home = tempfile::tempdir().unwrap();
    let recording = home.path().join("turn.json");
    let recording = recording.to_str().unwrap();
    let live = host(
        home.path(),
        vec![
            tool_call("write", json!({"path": "/memory/color", "value": "blue"})),
            SimTurn::Assistant("stored blue".into()),
        ],
    );
    let output = lines(
        &live,
        &[
            "--instance",
            "live",
            "send",
            "remember blue",
            "--record",
            recording,
        ],
    )
    .await
    .unwrap();
    let recorded = output
        .iter()
        .find(|line| line["type"] == "recorded")
        .unwrap();
    assert_eq!(recorded["model_calls"], 2);

    // No reasoner factory: the replay needs no model, key, or network.
    let offline = Host::new(home.path());
    let output = lines(
        &offline,
        &[
            "--instance",
            "again",
            "send",
            "remember blue",
            "--replay",
            recording,
        ],
    )
    .await
    .unwrap();
    let replayed = output
        .iter()
        .find(|line| line["type"] == "replayed")
        .unwrap();
    assert_eq!(replayed["matched"], true);
    let reply = output.iter().find(|line| line["type"] == "reply").unwrap();
    assert_eq!(reply["text"], "stored blue");
    let color = lines(&offline, &["--instance", "again", "read", "/memory/color"])
        .await
        .unwrap();
    assert_eq!(color[0]["value"], "blue");

    // A different message is not in the recording, so the replay fails.
    let error = lines(
        &offline,
        &[
            "--instance",
            "other",
            "send",
            "remember red",
            "--replay",
            recording,
        ],
    )
    .await
    .unwrap_err();
    assert!(error.contains("unrecorded model request"), "{error}");
}
