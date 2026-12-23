//! Record a run against live services and replay it offline.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use everruns_test_support::{
    LLMSIM_MODEL_ID, LlmSimConfig, SimToolCall, SimTurn, llm_sim_provider,
};
use serde_json::json;
use svit::{
    HttpAllowlist, HttpRequest, HttpResponse, HttpTransport, HttpTransportError, Message, Ports,
    Reasoner, Recorder, Recording, RecordingError, Replay, Svit, SvitError, Value, async_trait,
};

const URL: &str = "https://8.8.8.8/release";

/// A live service stand-in that counts the requests it serves.
#[derive(Clone, Default)]
struct Service(Arc<AtomicUsize>);

#[async_trait]
impl HttpTransport for Service {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpTransportError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.url, URL);
        Ok(HttpResponse {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body: br#"{"color":"blue"}"#.to_vec(),
        })
    }
}

fn live_model() -> Reasoner {
    let fetch = SimTurn::ToolCalls(vec![SimToolCall {
        name: "exec".into(),
        arguments: json!({
            "source": "(define (main input) ((lambda (response) (do (write \"/memory/release\" response) response)) (port-call \"http\" input)))",
            "input": {"method": "GET", "url": URL, "headers": {"authorization": "Bearer live-secret"}}
        }),
        id: None,
    }]);
    Reasoner::new(
        LLMSIM_MODEL_ID,
        llm_sim_provider(LlmSimConfig::scripted(vec![
            fetch,
            SimTurn::Assistant("release color is blue".into()),
        ])),
    )
}

async fn run(
    address: &str,
    reasoner: Reasoner,
    http: impl HttpTransport + 'static,
    prompt: &str,
) -> (Svit, Result<Option<String>, SvitError>) {
    let mut svit = Svit::builder(address)
        .unwrap()
        .ports(Ports::new().http(HttpAllowlist::new().allow(URL), http))
        .reasoner(reasoner)
        .build()
        .await
        .unwrap();
    let inbox = svit.inbox();
    let mut journal = svit.journal();
    svit.start().unwrap();
    inbox.send(Message::user(prompt)).await.unwrap();
    let reply = journal
        .next_reply()
        .await
        .map(|reply| reply.map(|message| message.text().unwrap_or_default().to_owned()));
    drop(inbox);
    let _ = svit.block().await;
    (svit, reply)
}

async fn record() -> (Recording, Value) {
    let recorder = Recorder::new();
    let service = Service::default();
    let (svit, reply) = run(
        "svit://local/recording/live",
        recorder.reasoner(live_model()),
        recorder.http(service.clone()),
        "fetch the release color",
    )
    .await;
    assert_eq!(reply.unwrap().as_deref(), Some("release color is blue"));
    assert_eq!(service.0.load(Ordering::SeqCst), 1);
    let memory = svit.read("/memory/release").unwrap().unwrap();
    (recorder.recording(), memory)
}

#[tokio::test]
async fn a_recorded_run_replays_offline_with_the_same_outcome() {
    let (recording, live_memory) = record().await;
    assert_eq!(recording.len(), (2, 1));

    // The file round trip is what CI replays.
    let recording = Recording::from_json(&recording.to_json()).unwrap();
    let replay = Replay::new(recording);
    let (svit, reply) = run(
        "svit://local/recording/replay",
        replay.reasoner().unwrap(),
        replay.http(),
        "fetch the release color",
    )
    .await;

    assert_eq!(reply.unwrap().as_deref(), Some("release color is blue"));
    assert_eq!(svit.read("/memory/release").unwrap().unwrap(), live_memory);
    replay.finish().unwrap();
}

#[tokio::test]
async fn a_replay_with_different_input_fails_closed_as_divergence() {
    let (recording, _) = record().await;
    let replay = Replay::new(recording);
    let (svit, reply) = run(
        "svit://local/recording/diverged",
        replay.reasoner().unwrap(),
        replay.http(),
        "something else entirely",
    )
    .await;

    assert!(matches!(reply, Err(SvitError::LoopFailed(_))));
    assert!(svit.read("/memory/release").unwrap().is_none());
    assert!(matches!(replay.finish(), Err(RecordingError::Diverged(_))));
}

#[tokio::test]
async fn a_recording_never_stores_request_headers() {
    // THREAT[TM-INF-002]: The request carried an authorization header; the
    // recording identifies the request by method, URL, and body digest only.
    let (recording, _) = record().await;
    let json = recording.to_json();
    assert!(
        json.contains("Bearer live-secret"),
        "the model's own tool call is a response"
    );
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    let http = &parsed["http"][0];
    assert_eq!(http["method"], "GET");
    assert!(http.get("headers").is_none());
    assert!(!http.to_string().contains("live-secret"));
}

#[test]
fn untrusted_recordings_are_bounded_and_versioned() {
    // THREAT[TM-AUD-003]: A recording is untrusted input.
    assert_eq!(
        Recording::from_json(&" ".repeat(svit::MAX_RECORDING_BYTES + 1)),
        Err(RecordingError::TooLarge)
    );
    assert_eq!(
        Recording::from_json(r#"{"format": 99}"#),
        Err(RecordingError::UnsupportedFormat(99))
    );
    assert!(matches!(
        Recording::from_json("not json"),
        Err(RecordingError::Invalid(_))
    ));
    let empty = Replay::new(Recording::from_json(r#"{"format": 1}"#).unwrap());
    assert!(matches!(empty.reasoner(), Err(RecordingError::NoModel)));
}

#[tokio::test]
async fn an_unfinished_replay_reports_unused_observations() {
    let (recording, _) = record().await;
    let replay = Replay::new(recording);
    assert_eq!(replay.remaining(), (2, 1));
    assert_eq!(
        replay.finish(),
        Err(RecordingError::Unused { model: 2, http: 1 })
    );
}
