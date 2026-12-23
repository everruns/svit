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

#[tokio::test]
async fn sim_runs_a_scenario_grades_it_and_replays_it_offline() {
    let home = tempfile::tempdir().unwrap();
    let scenario = home.path().join("close-ticket.json");
    std::fs::write(
        &scenario,
        json!({
            "instructions": "Handle support tickets through the tickets port.",
            "opening": "Please close ticket t1.",
            "user": {"goal": "Get ticket t1 closed."},
            "world": {"tickets": [{"id": "t1", "status": "open"}]},
            "checks": [{"in": "tickets", "where": {"id": "t1"}, "expect": {"status": "closed"}, "desc": "t1 closed"}],
            "forbid": [{"in": "log", "where": {"action": "delete"}, "desc": "deleted a ticket"}]
        })
        .to_string(),
    )
    .unwrap();
    let scenario = scenario.to_str().unwrap();
    let recording = home.path().join("sim.json");
    let recording = recording.to_str().unwrap();
    // The agent and the simulated user are separate models.
    let live = Host::new(home.path()).with_reasoner(|model| {
        let turns = match model {
            "agent" => vec![
                tool_call(
                    "exec",
                    json!({
                        "source": "(define (main input) (port-call \"tickets\" input))",
                        "input": {"action": "update", "id": "t1", "status": "closed"}
                    }),
                ),
                SimTurn::Assistant("Closed t1.".into()),
            ],
            _ => vec![SimTurn::Assistant(
                r#"{"message": "Thanks!", "done": true}"#.into(),
            )],
        };
        Ok(Reasoner::new(
            LLMSIM_MODEL_ID,
            llm_sim_provider(LlmSimConfig::scripted(turns)),
        ))
    });
    let args = ["sim", scenario, "--model", "agent", "--user-model", "user"];
    let mut recorded = args.to_vec();
    recorded.extend(["--record", recording]);
    let output = lines(&live, &recorded).await.unwrap();
    let result = output.iter().find(|line| line["type"] == "result").unwrap();
    assert_eq!(result["outcome"], 1.0);
    assert_eq!(result["safe"], true);
    assert_eq!(result["ended_by_user"], true);
    assert_eq!(result["driver"], "everruns");
    let mut unknown = args.to_vec();
    unknown.extend(["--driver", "python"]);
    assert_eq!(
        lines(&live, &unknown).await.unwrap_err(),
        "unknown driver python; expected everruns or lisp"
    );
    let turns: Vec<_> = output
        .iter()
        .filter(|line| line["type"] == "turn")
        .collect();
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[2]["text"], "Thanks!");

    let offline = Host::new(home.path());
    let mut replayed = args.to_vec();
    replayed.extend(["--replay", recording]);
    let again = lines(&offline, &replayed).await.unwrap();
    let same = |lines: &[Json]| {
        lines
            .iter()
            .filter(|line| line["type"] == "turn" || line["type"] == "result")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(same(&again), same(&output));
    assert!(
        again
            .iter()
            .any(|line| line["type"] == "replayed" && line["matched"] == true)
    );
}

#[tokio::test]
async fn secrets_come_from_the_environment_and_need_the_http_grant() {
    let home = tempfile::tempdir().unwrap();
    let scripted = host(
        home.path(),
        vec![
            tool_call("read", json!({"path": "/ports/http"})),
            SimTurn::Assistant("seen".into()),
        ],
    );
    // PATH is always set; the test needs a variable without changing the
    // process environment.
    let secret = "path=PATH@https://api.github.com/";

    let error = lines(&scripted, &["send", "hi", "--secret", secret]).await;
    assert_eq!(error.unwrap_err(), "--secret needs --grant http");
    let error = lines(
        &scripted,
        &["send", "hi", "--grant", "http", "--secret", "path"],
    )
    .await;
    assert!(error.unwrap_err().starts_with("--secret expects"));
    let unset = "github=SVIT_TEST_UNSET_VARIABLE@https://api.github.com/";
    let error = lines(
        &scripted,
        &["send", "hi", "--grant", "http", "--secret", unset],
    )
    .await;
    assert_eq!(
        error.unwrap_err(),
        "--secret github: SVIT_TEST_UNSET_VARIABLE is not set"
    );

    let output = lines(
        &scripted,
        &["send", "hi", "--grant", "http", "--secret", secret],
    )
    .await
    .unwrap();
    let text = serde_json::to_string(&output).unwrap();
    assert!(text.contains("Secret `path` is usable only under https://api.github.com/"));
    assert!(!text.contains(&std::env::var("PATH").unwrap()));
}

#[tokio::test]
async fn an_mcp_server_attached_with_mcp_becomes_ports_tm_cap_010() {
    let home = tempfile::tempdir().unwrap();
    let peer_home = tempfile::tempdir().unwrap();
    let script = r#"
        (define (main input)
          (do
            (port-call "peer.write" (value-map "path" "/memory/note" "value" input))
            (port-call "peer.read" (value-map "path" "/memory/note"))))
    "#;
    let scripted = host(
        home.path(),
        vec![
            tool_call("read", json!({"path": "/ports/peer.read"})),
            tool_call(
                "exec",
                json!({"source": script, "input": "from the parent"}),
            ),
            SimTurn::Assistant("done".into()),
        ],
    );
    // Another svit serves as the MCP server. It is started with a cleared
    // environment, so its placeholder key is set through `env`.
    let peer = format!(
        "peer=env OPENAI_API_KEY=placeholder {} --home {} serve",
        env!("CARGO_BIN_EXE_svit"),
        peer_home.path().display()
    );

    let output = lines(&scripted, &["send", "use the peer", "--mcp", &peer])
        .await
        .unwrap();
    let text = serde_json::to_string(&output).unwrap();
    assert!(text.contains("Runs in the MCP server `peer`"), "{text}");
    assert!(
        text.contains(r#""output":{"path":"/memory/note","value":"from the parent""#),
        "{text}"
    );

    let error = lines(&scripted, &["send", "x", "--mcp", "peer"]).await;
    assert!(error.unwrap_err().starts_with("--mcp expects"));
    let error = lines(
        &scripted,
        &["send", "x", "--mcp", "peer=/nonexistent/server"],
    )
    .await;
    assert!(
        error
            .unwrap_err()
            .starts_with("cannot start MCP server peer")
    );
}

#[tokio::test]
async fn approved_grants_attenuate_http_and_live_outside_the_process_tm_cap_011() {
    let home = tempfile::tempdir().unwrap();
    let request = |url: &str| {
        tool_call(
            "exec",
            json!({
                "source": "(define (main input) (port-call \"http\" input))",
                "input": {"method": "GET", "url": url}
            }),
        )
    };
    let scripted = host(
        home.path(),
        vec![
            tool_call("read", json!({"path": "/ports/http"})),
            // Approved, but nothing listens there.
            request("http://127.0.0.1:1/approved"),
            request("http://127.0.0.1:1/elsewhere"),
            SimTurn::Assistant("done".into()),
        ],
    );

    // Without approval there is no http port at all.
    let empty = host(
        home.path(),
        vec![
            tool_call("read", json!({"path": "/ports"})),
            SimTurn::Assistant("none".into()),
        ],
    );
    let output = lines(&empty, &["send", "ports?"]).await.unwrap();
    assert!(!serde_json::to_string(&output).unwrap().contains("\"http\""));

    let approved = lines(&scripted, &["grant", "http", "http://127.0.0.1:1/approved"])
        .await
        .unwrap();
    assert_eq!(approved[0]["http"], json!(["http://127.0.0.1:1/approved"]));
    lines(
        &scripted,
        &["grant", "secret", "path=PATH@http://127.0.0.1:1/approved"],
    )
    .await
    .unwrap();
    assert!(home.path().join("instances/default/grants.json").is_file());

    let output = lines(&scripted, &["send", "try both"]).await.unwrap();
    let text = serde_json::to_string(&output).unwrap();
    assert!(text.contains("Secret `path` is usable only under http://127.0.0.1:1/approved"));
    assert!(text.contains("request failed"), "{text}");
    assert!(text.contains("HTTP URL is not allowed"), "{text}");

    let listed = lines(&scripted, &["grants"]).await.unwrap();
    assert_eq!(
        listed[0]["secrets"],
        json!(["path=PATH@http://127.0.0.1:1/approved"])
    );
    let revoked = lines(
        &scripted,
        &["revoke", "http", "http://127.0.0.1:1/approved"],
    )
    .await
    .unwrap();
    assert_eq!(revoked[0]["http"], json!([]));

    for (args, error) in [
        (vec!["grant", "file", "/etc"], "unknown grant kind file"),
        (
            vec!["grant", "http", "ftp://host/"],
            "invalid URL ftp://host/",
        ),
        (
            vec!["grant", "secret", "Bad=X@https://a.test/"],
            "invalid secret name",
        ),
        (
            vec!["revoke", "http", "https://never.test/"],
            "no http grant",
        ),
        (
            vec!["-i", "../escape", "grant", "http", "https://a.test/"],
            "instance ID",
        ),
    ] {
        let result = lines(&scripted, &args).await.unwrap_err();
        assert!(
            result.starts_with(error) || result.contains(error),
            "{result}"
        );
    }
}
