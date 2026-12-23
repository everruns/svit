//! Replays a real-model session offline from a checked-in recording.
//!
//! By default the example answers every model call from
//! `recordings/recorded_session.json`, so it needs no API key or network and
//! is deterministic in CI. Set `SVIT_RECORD=1` (with `OPENAI_API_KEY`) to run
//! the same session against the live model and rewrite the recording.

use std::path::PathBuf;

use svit::{Message, OpenAI, Reasoner, Recorder, Recording, Replay, Svit, value};

const MODEL: &str = "gpt-6.1-terra";
const INSTRUCTIONS: &str = "Store durable facts in your process memory before replying. \
     Keep replies to one short sentence.";
const PROMPT: &str = "Remember that the release color is blue: write it to \
     /memory/release/color, then confirm.";

fn recording_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/recordings/recorded_session.json")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let live = std::env::var_os("SVIT_RECORD").is_some();
    let recorder = Recorder::new();
    let replay = if live {
        None
    } else {
        let json = std::fs::read_to_string(recording_path())?;
        Some(Replay::new(Recording::from_json(&json)?))
    };
    let reasoner = match &replay {
        Some(replay) => replay.reasoner()?,
        None => recorder.reasoner(Reasoner::new(MODEL, OpenAI::from_env()?)),
    };

    let mut svit = Svit::builder("svit://local/example/recorded-session")?
        .memory("release", value!({}))
        .instructions(INSTRUCTIONS)
        .reasoner(reasoner)
        .build()
        .await?;
    let inbox = svit.inbox();
    let mut journal = svit.journal();
    svit.start()?;
    inbox.send(Message::user(PROMPT)).await?;
    let reply = journal
        .next_reply()
        .await?
        .ok_or("the agent stopped before replying")?;
    drop(inbox);
    svit.block().await?;

    let reply = reply.text().unwrap_or_default().to_owned();
    assert!(!reply.is_empty());
    assert_eq!(svit.read("/memory/release/color")?, Some(value!("blue")));

    match replay {
        Some(replay) => {
            // Every recorded model call was requested again, in a matching
            // conversation, and nothing else was.
            replay.finish()?;
            println!("replayed reply={reply}");
        }
        None => {
            let recording = recorder.recording();
            std::fs::write(recording_path(), recording.to_json() + "\n")?;
            println!("recorded model_calls={} reply={reply}", recording.len().0);
        }
    }
    Ok(())
}
