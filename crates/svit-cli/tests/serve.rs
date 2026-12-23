//! `svit serve`: MCP over stdio with hot reload of scripts and instructions.

use std::time::{Duration, Instant};

use everruns_test_support::{
    LLMSIM_MODEL_ID, LlmSimConfig, SimToolCall, SimTurn, llm_sim_provider,
};
use serde_json::{Value as Json, json};
use svit::Reasoner;
use svit_cli::{Host, serve};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};

/// The edit-to-next-turn budget from the run-and-simulate decision.
const RELOAD_BUDGET: Duration = Duration::from_secs(2);

struct Client {
    writer: DuplexStream,
    lines: Lines<BufReader<DuplexStream>>,
    next_id: u64,
}

impl Client {
    async fn request(&mut self, method: &str, params: Json) -> Json {
        self.next_id += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let line = self.lines.next_line().await.unwrap().expect("a response");
        let response: Json = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], self.next_id);
        response
    }

    async fn call(&mut self, tool: &str, arguments: Json) -> Json {
        let response = self
            .request("tools/call", json!({"name": tool, "arguments": arguments}))
            .await;
        let result = &response["result"];
        assert_eq!(result["isError"], false, "{tool}: {result}");
        result["structuredContent"].clone()
    }

    /// Polls a tool until `done` holds and returns how long it took.
    async fn until(
        &mut self,
        tool: &str,
        arguments: Json,
        done: impl Fn(&Json) -> bool,
    ) -> Duration {
        let started = Instant::now();
        loop {
            if done(&self.call(tool, arguments.clone()).await) {
                return started.elapsed();
            }
            assert!(
                started.elapsed() < RELOAD_BUDGET * 3,
                "{tool} never changed"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test]
async fn serve_answers_mcp_and_hot_reloads_scripts_and_instructions() {
    let home = tempfile::tempdir().unwrap();
    let lib = home.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    let script = lib.join("greet.lisp");
    std::fs::write(&script, r#"(define (main input) "v1")"#).unwrap();
    let instructions = home.path().join("instructions.md");
    std::fs::write(&instructions, "Be brief.").unwrap();

    let host = Host::new(home.path()).with_reasoner(|_model| {
        Ok(Reasoner::new(
            LLMSIM_MODEL_ID,
            llm_sim_provider(LlmSimConfig::scripted(vec![
                SimTurn::ToolCalls(vec![SimToolCall {
                    name: "write".into(),
                    arguments: json!({"path": "/memory/color", "value": "blue"}),
                    id: None,
                }]),
                SimTurn::Assistant("stored blue".into()),
            ])),
        ))
    });
    let (client_writer, server_reader) = tokio::io::duplex(1 << 16);
    let (server_writer, client_reader) = tokio::io::duplex(1 << 16);
    let args = vec![
        "--watch-lib".to_owned(),
        lib.display().to_string(),
        "--watch-instructions".to_owned(),
        instructions.display().to_string(),
    ];
    let server = tokio::spawn(async move {
        serve(args, &host, BufReader::new(server_reader), server_writer).await
    });
    let mut client = Client {
        writer: client_writer,
        lines: BufReader::new(client_reader).lines(),
        next_id: 0,
    };

    let init = client
        .request("initialize", json!({"protocolVersion": "2025-06-18"}))
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "svit");
    let tools = client.request("tools/list", json!({})).await;
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["send", "read", "ls", "write", "exec", "log"]);

    // One turn through the warm process.
    let turn = client.call("send", json!({"text": "remember blue"})).await;
    assert_eq!(turn["reply"], "stored blue");
    let color = client.call("read", json!({"path": "/memory/color"})).await;
    assert_eq!(color["value"], "blue");

    // A script edit on disk reaches /lib within the budget.
    let greet = json!({"path": "/lib/greet"});
    client
        .until("exec", greet.clone(), |out| out["output"] == "v1")
        .await;
    std::fs::write(&script, r#"(define (main input) "v2")"#).unwrap();
    let elapsed = client
        .until("exec", greet, |out| out["output"] == "v2")
        .await;
    assert!(elapsed < RELOAD_BUDGET, "script reload took {elapsed:?}");

    // An instruction edit restarts the process with the new prompt.
    let thread = json!({"path": "/thread/instructions"});
    std::fs::write(&instructions, "Answer in one word.").unwrap();
    let elapsed = client
        .until("read", thread, |out| out["value"] == "Answer in one word.")
        .await;
    assert!(
        elapsed < RELOAD_BUDGET,
        "instruction reload took {elapsed:?}"
    );
    // State survives the restart.
    let color = client.call("read", json!({"path": "/memory/color"})).await;
    assert_eq!(color["value"], "blue");

    let unknown = client.request("nope", json!({})).await;
    assert_eq!(unknown["error"]["code"], -32601);
    drop(client);
    server.await.unwrap().unwrap();
}

/// Sends one raw HTTP request and returns the status code and body.
async fn http(port: u16, method: &str, target: &str, host: &str) -> (u16, String) {
    use tokio::io::AsyncReadExt;
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let request =
        format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let status = response[9..12].parse().unwrap();
    let body = response.split_once("\r\n\r\n").unwrap().1.to_owned();
    (status, body)
}

#[tokio::test]
async fn the_inspector_serves_read_only_state_to_loopback_hosts_only() {
    let home = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let host = Host::new(home.path()).with_reasoner(|_model| {
        Ok(Reasoner::new(
            LLMSIM_MODEL_ID,
            llm_sim_provider(LlmSimConfig::scripted(Vec::new())),
        ))
    });
    let (client_writer, server_reader) = tokio::io::duplex(1 << 16);
    let (server_writer, client_reader) = tokio::io::duplex(1 << 16);
    let args = vec!["--inspect".to_owned(), port.to_string()];
    let server = tokio::spawn(async move {
        serve(args, &host, BufReader::new(server_reader), server_writer).await
    });
    let mut client = Client {
        writer: client_writer,
        lines: BufReader::new(client_reader).lines(),
        next_id: 0,
    };
    client.request("initialize", json!({})).await;
    client
        .call("write", json!({"path": "/memory/color", "value": "blue"}))
        .await;

    let local = format!("127.0.0.1:{port}");
    let (status, page) = http(port, "GET", "/", &local).await;
    assert_eq!(status, 200);
    assert!(page.contains("Svit inspector"));
    let (status, body) = http(port, "GET", "/api/read?path=%2Fmemory%2Fcolor", &local).await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Json>(&body).unwrap()["value"],
        "blue"
    );
    let (_, body) = http(port, "GET", "/api/ls?path=/", &format!("localhost:{port}")).await;
    assert!(
        serde_json::from_str::<Json>(&body).unwrap()["entries"]
            .as_array()
            .unwrap()
            .contains(&json!("memory"))
    );
    let (_, body) = http(port, "GET", "/api/log?after=0&limit=500", &local).await;
    let entries = serde_json::from_str::<Json>(&body).unwrap()["entries"].clone();
    assert!(entries.as_array().unwrap().iter().any(|entry| {
        entry["type"] == "commit"
            && entry["paths"]
                .as_array()
                .unwrap()
                .contains(&json!("/memory/color"))
    }));

    // THREAT[TM-INF-003]: a rebinding page sends its own Host header, and the
    // inspector never changes state.
    assert_eq!(
        http(
            port,
            "GET",
            "/api/read?path=/memory",
            &format!("evil.test:{port}")
        )
        .await
        .0,
        403
    );
    assert_eq!(
        http(port, "POST", "/api/read?path=/memory", &local).await.0,
        405
    );
    assert_eq!(
        http(port, "GET", "/api/read?path=memory", &local).await.0,
        400
    );
    assert_eq!(http(port, "GET", "/nothing", &local).await.0, 404);

    drop(client);
    server.await.unwrap().unwrap();
}

#[test]
fn the_svit_binary_answers_mcp_on_stdout() {
    use std::io::{BufRead, Write};
    let home = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_svit"))
        .args(["--home", home.path().to_str().unwrap(), "serve"])
        // A placeholder key: this test runs no model turn.
        .env("OPENAI_API_KEY", "placeholder")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"ping"}}"#).unwrap();
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::BufReader::new(stdout).read_line(&mut line);
        let _ = sender.send(line);
    });
    let line = receiver.recv_timeout(Duration::from_secs(20));
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let response: Json = serde_json::from_str(&line.expect("svit serve did not answer")).unwrap();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"], json!({}));
}

#[tokio::test]
async fn a_running_serve_picks_up_an_approved_grant_tm_cap_011() {
    let home = tempfile::tempdir().unwrap();
    let host = Host::new(home.path()).with_reasoner(|_model| {
        Ok(Reasoner::new(
            LLMSIM_MODEL_ID,
            llm_sim_provider(LlmSimConfig::scripted(Vec::new())),
        ))
    });
    let (client_writer, server_reader) = tokio::io::duplex(1 << 16);
    let (server_writer, client_reader) = tokio::io::duplex(1 << 16);
    let serving = host.clone();
    let server = tokio::spawn(async move {
        serve(
            Vec::new(),
            &serving,
            BufReader::new(server_reader),
            server_writer,
        )
        .await
    });
    let mut client = Client {
        writer: client_writer,
        lines: BufReader::new(client_reader).lines(),
        next_id: 0,
    };
    client.request("initialize", json!({})).await;
    let ports = client.call("ls", json!({"path": "/ports"})).await;
    assert_eq!(ports["entries"], json!([]));

    let mut out = Vec::new();
    svit_cli::run(
        vec![
            "grant".into(),
            "http".into(),
            "https://api.github.com/".into(),
        ],
        &host,
        &mut out,
    )
    .await
    .unwrap();

    let elapsed = client
        .until("ls", json!({"path": "/ports"}), |ports| {
            ports["entries"] == json!(["http"])
        })
        .await;
    assert!(elapsed < RELOAD_BUDGET, "grant took {elapsed:?}");
    let http = client.call("read", json!({"path": "/ports/http"})).await;
    assert!(http["value"]["description"].is_string());

    drop(client);
    server.await.unwrap().unwrap();
}
