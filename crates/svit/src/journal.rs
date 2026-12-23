//! One ordered, resumable record of everything a Svit process did.
//!
//! Decision: hosts observe a Svit through one cursor over its journal instead
//! of re-merging separate commit, event, message, and completion channels.
//! Persisted processes read the adapter's durable journal, so a late, slow,
//! or restarted client resumes from a position instead of losing entries.
//! Volatile processes keep a bounded in-memory journal with the same shape.
//! Conversation, turn, and tool views are projections of entries, never
//! separate streams (see `knowledge/research/run-and-simulate.md`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use everruns_core::events::{Event, EventData};
use everruns_core::host::TurnStopReason;
use tokio::sync::watch;

use crate::reasoning::message_from_event;
use crate::{Change, Message, MessageRole};

/// Maximum entries one journal read returns.
pub const JOURNAL_PAGE: usize = 256;

/// Entries a volatile Svit retains in memory; older positions are reclaimed.
pub(crate) const VOLATILE_JOURNAL_CAPACITY: usize = 16_384;

/// One position in a Svit journal.
#[derive(Clone, Debug)]
pub struct JournalEntry {
    /// Total-order position, unique within one process journal.
    pub position: u64,
    /// What happened at this position.
    pub record: JournalRecord,
}

/// The record at one journal position.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum JournalRecord {
    /// One committed process transition: its resulting version and the
    /// canonical paths it touched.
    Commit(Change),
    /// One canonical reason/act event: an input, model output, tool call or
    /// result, or a turn boundary.
    Event(Box<Event>),
    /// A retained position whose payload was reclaimed by history retention.
    Reclaimed,
}

impl JournalEntry {
    /// Projects the conversation message this entry carries, if any.
    pub fn message(&self) -> Option<Message> {
        match &self.record {
            JournalRecord::Event(event) => message_from_event(event),
            _ => None,
        }
    }

    /// Returns the committed change at this position, if any.
    pub fn change(&self) -> Option<&Change> {
        match &self.record {
            JournalRecord::Commit(change) => Some(change),
            _ => None,
        }
    }

    /// Returns the canonical reasoning event at this position, if any.
    pub fn event(&self) -> Option<&Event> {
        match &self.record {
            JournalRecord::Event(event) => Some(event),
            _ => None,
        }
    }

    /// Reports whether this entry closes a reasoning turn.
    pub fn completes_turn(&self) -> bool {
        matches!(
            self.event().map(|event| &event.data),
            Some(EventData::TurnCompleted(_))
        )
    }

    /// Reports whether this entry closes a turn with a final answer, the only
    /// outcome that acknowledges the turn's input.
    pub fn answers_turn(&self) -> bool {
        matches!(
            self.event().map(|event| &event.data),
            Some(EventData::TurnCompleted(data))
                if data.final_message_id.is_some()
                    && data
                        .termination_reason
                        .is_some_and(|reason| reason != TurnStopReason::MaxTurnRequests)
        )
    }

    /// Reports whether this entry records a turn that ended in failure.
    pub fn fails_turn(&self) -> bool {
        matches!(
            self.event().map(|event| &event.data),
            Some(EventData::TurnFailed(_))
        )
    }
}

/// Where the reasoning loop stands, as published to journal cursors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum LoopState {
    /// Accepting work; the cursor waits for new entries.
    #[default]
    Open,
    /// The loop stopped cleanly; the cursor ends after the last entry.
    Stopped,
    /// The loop stopped with a sanitized diagnostic.
    Failed(String),
}

/// Writer side of one process journal: notification plus, for volatile
/// processes, the bounded in-memory entries.
///
/// The generation advances after every recorded entry; cursors wake on it and
/// read the authoritative journal, so a notification never carries a stale or
/// partial value.
pub(crate) struct JournalHub {
    generation: watch::Sender<u64>,
    loop_state: watch::Sender<LoopState>,
    volatile: Option<Arc<Mutex<VolatileJournal>>>,
}

/// Bounded in-memory journal of a volatile process.
#[derive(Default)]
pub(crate) struct VolatileJournal {
    next: u64,
    entries: VecDeque<JournalEntry>,
}

impl VolatileJournal {
    pub(crate) fn head(&self) -> u64 {
        self.next.saturating_sub(1)
    }

    pub(crate) fn read(&self, after: u64, limit: usize) -> Vec<JournalEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.position > after)
            .take(limit)
            .cloned()
            .collect()
    }
}

impl JournalHub {
    pub(crate) fn new(durable: bool) -> Self {
        Self {
            generation: watch::Sender::new(0),
            loop_state: watch::Sender::new(LoopState::Open),
            volatile: (!durable).then(|| {
                Arc::new(Mutex::new(VolatileJournal {
                    next: 1,
                    entries: VecDeque::new(),
                }))
            }),
        }
    }

    pub(crate) fn volatile(&self) -> Option<Arc<Mutex<VolatileJournal>>> {
        self.volatile.clone()
    }

    /// Records a commit. Durable adapters already wrote it to their journal.
    pub(crate) fn record_commit(&self, change: &Change) {
        self.record(|| JournalRecord::Commit(change.clone()));
    }

    /// Records a canonical event. Durable adapters already wrote it.
    pub(crate) fn record_event(&self, event: &Event) {
        self.record(|| JournalRecord::Event(Box::new(event.clone())));
    }

    fn record(&self, record: impl FnOnce() -> JournalRecord) {
        if let Some(volatile) = &self.volatile
            && let Ok(mut journal) = volatile.lock()
        {
            let position = journal.next;
            journal.next += 1;
            if journal.entries.len() == VOLATILE_JOURNAL_CAPACITY {
                journal.entries.pop_front();
            }
            journal.entries.push_back(JournalEntry {
                position,
                record: record(),
            });
        }
        self.generation.send_modify(|generation| *generation += 1);
    }

    pub(crate) fn set_loop_state(&self, state: LoopState) {
        self.loop_state.send_replace(state);
    }

    pub(crate) fn subscribe(&self) -> (watch::Receiver<u64>, watch::Receiver<LoopState>) {
        (self.generation.subscribe(), self.loop_state.subscribe())
    }
}

/// Reads one process journal by position.
#[async_trait]
pub(crate) trait JournalSource: Send + Sync {
    async fn read_journal(&self, after: u64, limit: usize) -> crate::Result<Vec<JournalEntry>>;
    async fn journal_head(&self) -> crate::Result<u64>;
}

/// A resumable cursor over one Svit journal.
///
/// Each cursor tracks its own position. [`Journal::next`] returns entries in
/// journal order, waits while the loop is open and the cursor has caught up,
/// and returns `None` once the loop stopped and every entry was read. A
/// cursor never lags: entries come from the journal, not a bounded channel.
/// Durable journals keep entries until history retention cuts them; a
/// volatile Svit keeps the newest 16,384 entries in memory.
pub struct Journal {
    source: Arc<dyn JournalSource>,
    generation: watch::Receiver<u64>,
    loop_state: watch::Receiver<LoopState>,
    position: u64,
    buffered: VecDeque<JournalEntry>,
}

impl Journal {
    pub(crate) fn new(source: Arc<dyn JournalSource>, hub: &JournalHub, after: u64) -> Self {
        let (generation, loop_state) = hub.subscribe();
        Self {
            source,
            generation,
            loop_state,
            position: after,
            buffered: VecDeque::new(),
        }
    }

    /// Returns the position of the last entry this cursor returned, or the
    /// position it was opened after.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Reads up to `limit` entries after `after` without moving the cursor.
    pub async fn read(&self, after: u64, limit: usize) -> crate::SvitResult<Vec<JournalEntry>> {
        Ok(self
            .source
            .read_journal(after, limit.clamp(1, JOURNAL_PAGE))
            .await?)
    }

    /// Returns the entries already recorded after this cursor without waiting.
    ///
    /// Suits frame-driven hosts that poll on a tick. Returns an empty page
    /// when caught up, and [`crate::SvitError::LoopFailed`] once a failed
    /// loop's entries were all returned.
    pub async fn ready(&mut self) -> crate::SvitResult<Vec<JournalEntry>> {
        let mut entries: Vec<JournalEntry> = self.buffered.drain(..).collect();
        if entries.is_empty() {
            let state = self.loop_state.borrow_and_update().clone();
            entries = self
                .source
                .read_journal(self.position, JOURNAL_PAGE)
                .await?;
            if entries.is_empty()
                && let LoopState::Failed(diagnostic) = state
            {
                return Err(crate::SvitError::LoopFailed(diagnostic));
            }
        }
        if let Some(last) = entries.last() {
            self.position = last.position;
        }
        Ok(entries)
    }

    /// Returns the final agent message of the next answered turn.
    ///
    /// Skips entries until a turn completes with a final answer. Returns
    /// `Ok(None)` when the loop stops first.
    pub async fn next_reply(&mut self) -> crate::SvitResult<Option<Message>> {
        let mut answer = None;
        while let Some(entry) = self.next().await? {
            if let Some(message) = entry.message()
                && message.role == MessageRole::Agent
            {
                answer = Some(message);
            }
            if entry.answers_turn() && answer.is_some() {
                return Ok(answer);
            }
        }
        Ok(None)
    }

    /// Returns the next entry, waiting while the loop is open.
    ///
    /// Returns `Ok(None)` after the loop stopped and the journal is drained,
    /// and [`crate::SvitError::LoopFailed`] after a failed loop is drained.
    pub async fn next(&mut self) -> crate::SvitResult<Option<JournalEntry>> {
        loop {
            if let Some(entry) = self.buffered.pop_front() {
                self.position = entry.position;
                return Ok(Some(entry));
            }
            // Mark the current generation seen before reading, so an entry
            // recorded during the read still wakes the wait below.
            self.generation.borrow_and_update();
            let state = self.loop_state.borrow_and_update().clone();
            let page = self
                .source
                .read_journal(self.position, JOURNAL_PAGE)
                .await?;
            if !page.is_empty() {
                self.buffered.extend(page);
                continue;
            }
            match state {
                LoopState::Open => {}
                LoopState::Stopped => return Ok(None),
                LoopState::Failed(diagnostic) => {
                    return Err(crate::SvitError::LoopFailed(diagnostic));
                }
            }
            tokio::select! {
                changed = self.generation.changed() => if changed.is_err() { return Ok(None) },
                changed = self.loop_state.changed() => if changed.is_err() { return Ok(None) },
            }
        }
    }
}
