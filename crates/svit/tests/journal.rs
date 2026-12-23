//! The journal is the single ordered, resumable record of a Svit.

use everruns_test_support::{
    LLMSIM_MODEL_ID, LlmSimConfig, SimToolCall, SimTurn, llm_sim_provider,
};
use serde_json::json;
use svit::{JournalEntry, Message, Reasoner, Svit, SvitError, value};

fn scripted(turns: Vec<SimTurn>) -> Reasoner {
    Reasoner::new(
        LLMSIM_MODEL_ID,
        llm_sim_provider(LlmSimConfig::scripted(turns)),
    )
}

fn write_then_answer(path: &str, answer: &str) -> Vec<SimTurn> {
    vec![
        SimTurn::ToolCalls(vec![SimToolCall {
            name: "write".into(),
            arguments: json!({"path": path, "value": "blue"}),
            id: None,
        }]),
        SimTurn::Assistant(answer.into()),
    ]
}

async fn drain(journal: &mut svit::Journal) -> Vec<JournalEntry> {
    let mut entries = Vec::new();
    while let Some(entry) = journal.next().await.unwrap() {
        entries.push(entry);
    }
    entries
}

fn touches(entry: &JournalEntry, path: &str) -> bool {
    entry.change().is_some_and(|change| change.touches(path))
}

fn assert_ordered(entries: &[JournalEntry]) {
    assert!(
        entries
            .windows(2)
            .all(|pair| pair[0].position < pair[1].position),
        "journal positions must strictly increase"
    );
}

#[tokio::test]
async fn one_cursor_orders_commits_events_and_the_turn_boundary() {
    let mut svit = Svit::builder("svit://local/journal/volatile")
        .unwrap()
        .reasoner(scripted(write_then_answer("/memory/color", "stored")))
        .build()
        .await
        .unwrap();
    let mut journal = svit.journal();
    let inbox = svit.inbox();
    svit.start().unwrap();
    inbox.send(Message::user("remember blue")).await.unwrap();
    drop(inbox);
    svit.block().await.unwrap();

    let entries = drain(&mut journal).await;
    assert_ordered(&entries);
    let enqueue = entries.iter().position(|e| touches(e, "/inbox")).unwrap();
    let write = entries
        .iter()
        .position(|e| touches(e, "/memory/color"))
        .unwrap();
    let answer = entries
        .iter()
        .position(|e| {
            e.message().and_then(|m| m.text().map(str::to_owned)) == Some("stored".into())
        })
        .unwrap();
    let completed = entries
        .iter()
        .rposition(JournalEntry::completes_turn)
        .unwrap();
    assert!(enqueue < write && write < answer && answer < completed);
    assert_eq!(svit.read("/memory/color").unwrap(), Some(value!("blue")));
}

#[tokio::test]
async fn a_late_cursor_sees_everything_and_can_resume_from_a_position() {
    let mut svit = Svit::builder("svit://local/journal/late")
        .unwrap()
        .reasoner(scripted(write_then_answer("/memory/color", "stored")))
        .build()
        .await
        .unwrap();
    let inbox = svit.inbox();
    svit.start().unwrap();
    inbox.send(Message::user("remember blue")).await.unwrap();
    drop(inbox);
    svit.block().await.unwrap();

    // Opened after the turn: no broadcast buffer to miss.
    let all = drain(&mut svit.journal()).await;
    assert!(all.iter().any(JournalEntry::completes_turn));
    let middle = all[all.len() / 2].position;
    let tail = drain(&mut svit.journal_after(middle)).await;
    assert_eq!(
        tail.iter().map(|e| e.position).collect::<Vec<_>>(),
        all.iter()
            .filter(|e| e.position > middle)
            .map(|e| e.position)
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_failed_loop_ends_the_cursor_with_its_diagnostic() {
    let mut svit = Svit::builder("svit://local/journal/failed")
        .unwrap()
        .max_iterations(1)
        .reasoner(scripted(write_then_answer("/memory/color", "unreached")))
        .build()
        .await
        .unwrap();
    let mut journal = svit.journal();
    let inbox = svit.inbox();
    svit.start().unwrap();
    inbox.send(Message::user("finish")).await.unwrap();
    assert!(svit.block().await.is_err());

    let mut seen = 0;
    let error = loop {
        match journal.next().await {
            Ok(Some(_)) => seen += 1,
            Ok(None) => panic!("a failed loop must not end cleanly"),
            Err(error) => break error,
        }
    };
    assert!(seen > 0);
    assert!(
        matches!(error, SvitError::LoopFailed(ref d) if d.contains("iterations")),
        "{error}"
    );
}

#[tokio::test]
#[cfg(feature = "persistence-turso")]
async fn a_persisted_journal_survives_a_new_svit_and_matches_the_store() {
    use svit::{JournalRecord, Process, TursoProcessStore};

    let store = TursoProcessStore::memory().await.unwrap();
    let process = store
        .create(Process::new("svit://local/journal/persisted").unwrap())
        .await
        .unwrap();
    let mut svit = Svit::persisted(process)
        .unwrap()
        .reasoner(scripted(write_then_answer("/memory/color", "stored")))
        .build()
        .await
        .unwrap();
    let mut live = svit.journal();
    let inbox = svit.inbox();
    svit.start().unwrap();
    inbox.send(Message::user("remember blue")).await.unwrap();
    drop(inbox);
    svit.block().await.unwrap();
    let live = drain(&mut live).await;
    assert_ordered(&live);
    assert!(live.iter().any(|e| touches(e, "/memory/color")));
    assert!(live.iter().any(JournalEntry::completes_turn));
    assert!(
        live.iter()
            .all(|e| !matches!(e.record, JournalRecord::Reclaimed))
    );
    drop(svit);

    // A new Svit over the same store reads the identical journal.
    let reopened = store
        .resume("svit://local/journal/persisted")
        .await
        .unwrap();
    let stored = reopened.read_journal(0, svit::JOURNAL_PAGE).await.unwrap();
    assert_eq!(
        stored.iter().map(|e| e.position).collect::<Vec<_>>()[..live.len()],
        live.iter().map(|e| e.position).collect::<Vec<_>>()[..]
    );
    let resumed = Svit::persisted(reopened)
        .unwrap()
        .reasoner(scripted(vec![SimTurn::Assistant("unused".into())]))
        .build()
        .await
        .unwrap();
    let last = live.last().unwrap().position;
    let after = resumed.journal_after(last).read(last, 16).await.unwrap();
    assert!(after.iter().all(|e| e.position > last));
}
