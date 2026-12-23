//! Process-owned reasoning loop implemented by Everruns.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use everruns_core::capabilities::{Capability, SystemPromptContext};

use everruns::CapabilityRef;
use everruns_contracts::error::Result as EverrunsResult;
use everruns_contracts::typed_id::{MessageId, SessionId};
use everruns_contracts::{AgentLoopError, DriverRegistry, ToolResultImage};
use everruns_core::events::{Event, EventData, EventRequest, ToolCompletedData};
use everruns_core::host::{
    EventDurability, EventLog, EventLogError, EventPage, EventReadLimit, EventReadRequest,
    EventReader, EventSink, EventSinkError, HostBackends, HostComposition, InProcessRuntime,
    InProcessRuntimeBuilder, TurnResult, TurnStopReason,
};
use everruns_core::message_retriever::InputMessage;
use everruns_core::tools::{Tool, ToolExecutionResult};
use everruns_core::{CompactionCheckpointStore, ContentPart};
use everruns_core::{RuntimeMessage as Message, RuntimeMessageRole as MessageRole};
use serde_json::{Value as JsonValue, json};
use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::journal::{
    Journal, JournalEntry, JournalHub, JournalSource, LoopState, VolatileJournal,
};
use crate::thread_history::VolatileThreadEventLog;
use crate::tools::{FunctionTool, tool_error, tool_json};
use crate::{
    Activation, ActivationHook, Change, DurableProcessHandle, Limits, MessageIntent, Mount, Ports,
    Process, ProcessBuilder, ProcessId, Reasoner, Script, ThreadHistoryCut, ThreadHistoryRetention,
    Value,
};

const THREAD_STATE_PATH: &str = "/thread";
const THREAD_STATE_FORMAT: &str = "svit-thread@8";
const PREVIOUS_THREAD_STATE_FORMAT: &str = "svit-thread@7";
const LEGACY_THREAD_STATE_FORMAT: &str = "svit-thread@6";
const PROCESS_CAPABILITY_ID: &str = "svit";
const SVIT_SYSTEM_PROMPT: &str = "You operate one Svit process. Use its memory tree for durable facts and working state. Svit owns the process state, conversation history, and execution environment. Use only the capabilities supplied by Svit, and treat committed process state as authoritative. Discover host integrations under /ports.\n\nScripts are first-class process state under /lib. Discover /lib before reusing a script. For an operation you expect to reuse, write a named /lib script with source and documentation; source must define (main input), then run it through exec with path /lib/name and input. For a one-off operation, provide source directly to exec. Either form can call ports and write durable state. Inside Svit Lisp, use (exec \"/lib/name\" input) for a script and (port-call \"name\" input) for an attached port. A port response is activation-local; reduce large JSON with (jq filter value), then persist or return only the small derived result. Use (search path pattern) to search the process tree; jq and search return Svit values and do not appear under /ports. before writing or modifying Lisp, call (runtime-builtins) to inspect the Svit-provided helper names, signatures, categories, and descriptions available to guest code. Construct persistent object inputs with (value-map \"key\" value ...), for example (port-call \"http\" (value-map \"method\" \"GET\" \"url\" \"https://example.com\")). A port call uses only the authority attached by this Svit host and is an immediate external effect, even when invoked from a transactional script.";

/// Failure to construct or run a Svit process.
#[derive(Debug, Error)]
pub enum SvitError {
    /// The reasoning loop or durable event protocol failed.
    #[error("Svit reasoning failed: {0}")]
    Reasoning(String),

    /// The shared process state could not be locked.
    #[error("Svit process is unavailable")]
    ProcessUnavailable,

    /// A Svit process transition failed.
    #[error(transparent)]
    Process(#[from] crate::Error),

    /// No reasoning model and provider were configured.
    #[error("Svit reasoner is required")]
    MissingReasoner,

    /// Internal loop assembly did not receive its owning process.
    #[error("Svit process is required")]
    MissingProcess,

    /// The inbox no longer accepts new messages.
    #[error("Svit inbox is closed")]
    InboxClosed,

    /// The process loop has already started.
    #[error("Svit process loop has already started")]
    AlreadyStarted,

    /// The process loop has not started.
    #[error("Svit process loop has not started")]
    NotStarted,

    /// A committed inbox value is not an Everruns message.
    #[error("invalid Svit inbox message: {0}")]
    InvalidInbox(String),

    /// The independently running process task failed.
    #[error("Svit process task failed")]
    TaskFailed,

    /// A completed turn did not produce an assistant message.
    #[error("Svit turn completed without an assistant message")]
    MissingOutboxMessage,

    /// The process loop stopped with a sanitized failure.
    #[error("Svit process loop failed: {0}")]
    LoopFailed(String),
}

/// Failure while observing a transient Svit stream.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ObserveError {
    /// No observation is currently available without waiting.
    #[error("no Svit observation is available")]
    Empty,
    /// The observed Svit instance closed this stream.
    #[error("Svit observation stream is closed")]
    Closed,
    /// The observer fell behind and missed committed observations.
    #[error("Svit observer missed {0} observations")]
    Lagged(u64),
}

impl From<AgentLoopError> for SvitError {
    fn from(error: AgentLoopError) -> Self {
        Self::Reasoning(error.to_string())
    }
}

/// Result returned by the runnable Svit API.
pub type SvitResult<T> = std::result::Result<T, SvitError>;

/// Operational event published by a running Svit instance.
#[derive(Clone, Debug)]
pub enum SvitEvent {
    /// Process state changed through a committed host or reasoning transition.
    ///
    /// `changed` lists the canonical paths the transition touched, so an
    /// observer re-reads exactly what went stale instead of everything. It is
    /// still not a state-bearing event: hosts read owned values back through
    /// [`Svit::read`] rather than retaining the mutable process tree.
    ///
    /// Mount nodes are covered only when this process wrote them. Nothing
    /// reports an external change to a mounted source, so a client caching
    /// mount content can still be stale (`L-045`).
    Committed(Change),
    /// One canonical reasoning event appended to this Svit's paged history.
    ///
    /// This is an observation, not a node in the process memory tree. Hosts
    /// can retain a bounded presentation window or retrieve one through
    /// [`Svit::recent_events`].
    CanonicalEvent(Box<Event>),
    /// One message projected from a newly committed canonical reasoning event.
    Message(Box<Message>),
    /// The independently running process loop stopped with a sanitized failure.
    Failed(String),
}

/// One configured, independently running Svit process.
pub struct Svit {
    reasoning: Option<ReasoningLoop>,
    process: ProcessState,
    session_id: SessionId,
    inbox_state: Arc<AsyncMutex<InboxState>>,
    command_sender: mpsc::UnboundedSender<RuntimeCommand>,
    command_receiver: Option<mpsc::UnboundedReceiver<RuntimeCommand>>,
    outbox_sender: broadcast::Sender<Message>,
    ports: Option<Ports>,
    event_sender: broadcast::Sender<SvitEvent>,
    task: Option<JoinHandle<SvitResult<ReasoningLoop>>>,
}

/// Cloneable handle for committing messages to one Svit process inbox.
#[derive(Clone)]
pub struct Inbox {
    process: ProcessState,
    state: Arc<AsyncMutex<InboxState>>,
    command_sender: mpsc::UnboundedSender<RuntimeCommand>,
}

/// Observer for completed messages emitted by one Svit instance.
pub struct Outbox {
    receiver: broadcast::Receiver<Message>,
}

/// Observer for operational events emitted by one Svit instance.
pub struct Events {
    receiver: broadcast::Receiver<SvitEvent>,
}

struct InboxState {
    accepting: bool,
}

#[derive(Clone, Copy)]
enum RuntimeCommand {
    Wake,
    Stop,
}

#[derive(Clone)]
struct ProcessState {
    view: Arc<Mutex<Process>>,
    owner: Arc<AsyncMutex<Box<dyn ProcessOwner>>>,
    event_sender: broadcast::Sender<SvitEvent>,
    event_log: Arc<dyn EventLog>,
    compaction_checkpoints: Arc<dyn CompactionCheckpointStore>,
    thread_retention: Arc<dyn ThreadHistoryRetention>,
    turn_input: Arc<Mutex<TurnInput>>,
    journal: Arc<JournalHub>,
    durable: bool,
}

/// The inbox head a running turn consumes. A durable process acknowledges it
/// in the same commit as the turn's terminal event, so a crash between the
/// two can no longer leave an answered input queued to run again.
#[derive(Default)]
enum TurnInput {
    #[default]
    Idle,
    Pending(Value),
    Acknowledged,
}

struct SvitEventSink {
    sender: broadcast::Sender<SvitEvent>,
}

impl EventSink for SvitEventSink {
    fn try_send(&self, event: Event) -> Result<(), EventSinkError> {
        let _ = self
            .sender
            .send(SvitEvent::CanonicalEvent(Box::new(event.clone())));
        if let Some(message) = message_from_event(&event) {
            let _ = self.sender.send(SvitEvent::Message(Box::new(message)));
        }
        Ok(())
    }
}

impl ProcessState {
    fn volatile(process: Process) -> Self {
        let view = Arc::new(Mutex::new(process.clone()));
        let (event_sender, _) = broadcast::channel(64);
        // The volatile log owns its compaction checkpoints so a volatile Svit
        // can reclaim canonical history under the same retention rules as a
        // durable one instead of growing for its whole lifetime.
        let event_log = Arc::new(VolatileThreadEventLog::new());
        let compaction_checkpoints = Arc::new(event_log.checkpoint_store());
        Self {
            view,
            owner: Arc::new(AsyncMutex::new(Box::new(VolatileProcess { process }))),
            event_sender,
            thread_retention: event_log.clone(),
            event_log,
            compaction_checkpoints,
            turn_input: Arc::default(),
            journal: Arc::new(JournalHub::new(false)),
            durable: false,
        }
    }

    fn persisted(handle: impl DurableProcessHandle + 'static) -> crate::Result<Self> {
        let process = handle.process_projection();
        let event_log = handle.event_log();
        let compaction_checkpoints = handle.compaction_checkpoint_store();
        let thread_retention = handle.thread_history_retention();
        let (event_sender, _) = broadcast::channel(64);
        Ok(Self {
            view: Arc::new(Mutex::new(process)),
            owner: Arc::new(AsyncMutex::new(Box::new(PersistedProcess { handle }))),
            event_sender,
            event_log,
            compaction_checkpoints,
            thread_retention,
            turn_input: Arc::default(),
            journal: Arc::new(JournalHub::new(true)),
            durable: true,
        })
    }

    fn view(&self) -> Arc<Mutex<Process>> {
        self.view.clone()
    }

    /// Records a committed change in the journal, then notifies observers.
    fn publish(&self, change: &Change) {
        self.journal.record_commit(change);
        publish_committed(&self.event_sender, change);
    }

    fn journal_source(&self) -> Arc<dyn JournalSource> {
        Arc::new(ProcessJournal {
            owner: self.owner.clone(),
            volatile: self.journal.volatile(),
        })
    }

    fn event_sender(&self) -> broadcast::Sender<SvitEvent> {
        self.event_sender.clone()
    }

    async fn write(&self, path: &str, value: Value) -> crate::Result<Change> {
        let mut owner = self.owner.lock().await;
        let change = owner.write(path, value).await?;
        self.refresh_view(owner.as_ref())?;
        self.publish(&change);
        Ok(change)
    }

    async fn remove(&self, path: &str) -> crate::Result<Change> {
        let mut owner = self.owner.lock().await;
        let change = owner.remove(path).await?;
        self.refresh_view(owner.as_ref())?;
        self.publish(&change);
        Ok(change)
    }

    async fn exec(
        &self,
        path: &str,
        input: Value,
        ports: Option<&Ports>,
    ) -> crate::Result<Activation> {
        let mut owner = self.owner.lock().await;
        let activation = owner.exec(path, input, ports).await?;
        self.refresh_view(owner.as_ref())?;
        self.publish(&activation_change(&activation));
        Ok(activation)
    }

    async fn enqueue_inbox(&self, value: Value) -> crate::Result<Change> {
        let mut owner = self.owner.lock().await;
        let change = owner.enqueue_inbox(value).await?;
        self.refresh_view(owner.as_ref())?;
        self.publish(&change);
        Ok(change)
    }

    async fn acknowledge_inbox(&self, expected: &Value) -> crate::Result<Change> {
        let mut owner = self.owner.lock().await;
        let change = owner.acknowledge_inbox(expected).await?;
        self.refresh_view(owner.as_ref())?;
        self.publish(&change);
        Ok(change)
    }

    /// Marks the inbox head the next turn consumes. Volatile processes have
    /// no crash window and keep acknowledging after the turn returns.
    fn begin_turn_input(&self, value: &Value) -> crate::Result<()> {
        if self.durable {
            *self
                .turn_input
                .lock()
                .map_err(|_| crate::Error::ControlUnavailable)? = TurnInput::Pending(value.clone());
        }
        Ok(())
    }

    /// Clears the turn input and reports whether its acknowledgement already
    /// committed with the turn's terminal event.
    fn finish_turn_input(&self) -> crate::Result<bool> {
        let input = std::mem::take(
            &mut *self
                .turn_input
                .lock()
                .map_err(|_| crate::Error::ControlUnavailable)?,
        );
        Ok(matches!(input, TurnInput::Acknowledged))
    }

    /// Returns the pending turn input when `request` records a turn that
    /// reached its final answer, the only outcome that may consume the input.
    fn acknowledged_by(&self, request: &EventRequest) -> Result<Option<Value>, EventLogError> {
        let answered = matches!(
            &request.data,
            EventData::TurnCompleted(data)
                if data.final_message_id.is_some()
                    && data
                        .termination_reason
                        .is_some_and(|reason| reason != TurnStopReason::MaxTurnRequests)
        );
        if !answered {
            return Ok(None);
        }
        let input = self.turn_input.lock().map_err(|_| EventLogError::Backend {
            detail: "Svit turn input lock is unavailable".into(),
        })?;
        Ok(match &*input {
            TurnInput::Pending(value) => Some(value.clone()),
            TurnInput::Idle | TurnInput::Acknowledged => None,
        })
    }

    async fn append_acknowledging_input(
        &self,
        request: EventRequest,
        expected: Value,
    ) -> Result<Event, EventLogError> {
        let mut owner = self.owner.lock().await;
        let (event, change) = owner
            .append_event_acknowledging_inbox(request, &expected)
            .await?;
        *self.turn_input.lock().map_err(|_| EventLogError::Backend {
            detail: "Svit turn input lock is unavailable".into(),
        })? = TurnInput::Acknowledged;
        self.refresh_view(owner.as_ref())
            .map_err(event_log_corruption)?;
        self.publish(&change);
        Ok(event)
    }

    async fn attach_mount(&self, name: String, mount: Mount) -> crate::Result<Change> {
        let mut owner = self.owner.lock().await;
        let change = owner.attach_mount(name, mount).await?;
        self.refresh_view(owner.as_ref())?;
        self.publish(&change);
        Ok(change)
    }

    async fn initialize_thread_state(&self, value: Value) -> crate::Result<()> {
        let mut owner = self.owner.lock().await;
        let change = owner.initialize_thread_state(value).await?;
        self.refresh_view(owner.as_ref())?;
        self.publish(&change);
        Ok(())
    }

    async fn replace_thread_state(&self, value: Value) -> crate::Result<()> {
        let mut owner = self.owner.lock().await;
        let change = owner.replace_thread_state(value).await?;
        self.refresh_view(owner.as_ref())?;
        self.publish(&change);
        Ok(())
    }

    async fn replace_ports(&self, value: Value) -> crate::Result<()> {
        let mut owner = self.owner.lock().await;
        let change = owner.replace_ports(value).await?;
        self.refresh_view(owner.as_ref())?;
        self.publish(&change);
        Ok(())
    }

    async fn import_thread_events(&self, events: &[Event]) -> crate::Result<()> {
        if self.durable {
            return self.owner.lock().await.import_thread_events(events).await;
        }
        for event in events {
            self.event_log
                .append(event_request_from(event))
                .await
                .map_err(|error| crate::Error::InvalidPersistence(error.to_string()))?;
        }
        Ok(())
    }

    async fn recent_thread_events(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> crate::Result<Vec<Event>> {
        if self.durable {
            return self
                .owner
                .lock()
                .await
                .recent_thread_events(session_id, limit)
                .await;
        }
        if limit == 0 || limit > 4096 {
            return Err(crate::Error::ResourceLimitExceeded("recent thread events"));
        }
        let page_limit = EventReadLimit::default();
        let mut request = EventReadRequest::new(session_id, page_limit);
        let mut recent = std::collections::VecDeque::with_capacity(limit);
        loop {
            let page = self
                .event_log
                .read_page(request)
                .await
                .map_err(|error| crate::Error::InvalidPersistence(error.to_string()))?;
            for event in page.events {
                if recent.len() == limit {
                    recent.pop_front();
                }
                recent.push_back(event);
            }
            let Some(cursor) = page.next_cursor else {
                return Ok(recent.into());
            };
            request = EventReadRequest::from_cursor(cursor, page_limit);
        }
    }

    async fn recent_thread_messages(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> crate::Result<Vec<Event>> {
        if self.durable {
            return self
                .owner
                .lock()
                .await
                .recent_thread_messages(session_id, limit)
                .await;
        }
        if limit == 0 || limit > 4096 {
            return Err(crate::Error::ResourceLimitExceeded(
                "recent thread messages",
            ));
        }
        let page_limit = EventReadLimit::default();
        let mut request = EventReadRequest::new(session_id, page_limit);
        let mut recent = std::collections::VecDeque::with_capacity(limit);
        loop {
            let page = self
                .event_log
                .read_page(request)
                .await
                .map_err(|error| crate::Error::InvalidPersistence(error.to_string()))?;
            for event in page
                .events
                .into_iter()
                .filter(|event| message_from_event(event).is_some())
            {
                if recent.len() == limit {
                    recent.pop_front();
                }
                recent.push_back(event);
            }
            let Some(cursor) = page.next_cursor else {
                return Ok(recent.into());
            };
            request = EventReadRequest::from_cursor(cursor, page_limit);
        }
    }

    async fn retained_thread_events_from(&self, session_id: SessionId) -> crate::Result<i32> {
        self.thread_retention.retained_from(session_id).await
    }

    async fn compacted_thread_events_through(&self, session_id: SessionId) -> crate::Result<i32> {
        self.thread_retention.compacted_through(session_id).await
    }

    async fn cut_thread_events(
        &self,
        session_id: SessionId,
        through_sequence: i32,
    ) -> crate::Result<ThreadHistoryCut> {
        self.thread_retention
            .cut_thread_events(session_id, through_sequence)
            .await
    }

    async fn continues_thread_history(&self, session_id: SessionId) -> crate::Result<bool> {
        if !self.durable {
            return Ok(false);
        }
        self.owner
            .lock()
            .await
            .continues_thread_history(session_id)
            .await
    }

    fn refresh_view(&self, owner: &dyn ProcessOwner) -> crate::Result<()> {
        let process = owner.process_projection();
        *self
            .view
            .lock()
            .map_err(|_| crate::Error::ControlUnavailable)? = process;
        Ok(())
    }
}

#[async_trait]
trait ProcessOwner: Send + Sync {
    fn process_projection(&self) -> Process;
    async fn write(&mut self, path: &str, value: Value) -> crate::Result<Change>;
    async fn remove(&mut self, path: &str) -> crate::Result<Change>;
    async fn exec(
        &mut self,
        path: &str,
        input: Value,
        ports: Option<&Ports>,
    ) -> crate::Result<Activation>;
    async fn enqueue_inbox(&mut self, value: Value) -> crate::Result<Change>;
    async fn acknowledge_inbox(&mut self, expected: &Value) -> crate::Result<Change>;
    async fn append_event_acknowledging_inbox(
        &mut self,
        request: EventRequest,
        expected: &Value,
    ) -> Result<(Event, Change), EventLogError>;
    async fn attach_mount(&mut self, name: String, mount: Mount) -> crate::Result<Change>;
    async fn initialize_thread_state(&mut self, value: Value) -> crate::Result<Change>;
    async fn replace_thread_state(&mut self, value: Value) -> crate::Result<Change>;
    async fn replace_ports(&mut self, value: Value) -> crate::Result<Change>;
    async fn import_thread_events(&self, events: &[Event]) -> crate::Result<()>;
    async fn recent_thread_events(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> crate::Result<Vec<Event>>;
    async fn recent_thread_messages(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> crate::Result<Vec<Event>>;
    async fn continues_thread_history(&self, session_id: SessionId) -> crate::Result<bool>;
    async fn read_journal(&self, after: u64, limit: usize) -> crate::Result<Vec<JournalEntry>>;
    async fn journal_head(&self) -> u64;
}

/// Reads a process journal without holding the journal hub, so a cursor
/// ends once every writer handle is dropped.
struct ProcessJournal {
    owner: Arc<AsyncMutex<Box<dyn ProcessOwner>>>,
    volatile: Option<Arc<Mutex<VolatileJournal>>>,
}

#[async_trait]
impl JournalSource for ProcessJournal {
    async fn read_journal(&self, after: u64, limit: usize) -> crate::Result<Vec<JournalEntry>> {
        if let Some(volatile) = &self.volatile {
            return Ok(volatile
                .lock()
                .map_err(|_| crate::Error::ControlUnavailable)?
                .read(after, limit));
        }
        self.owner.lock().await.read_journal(after, limit).await
    }

    async fn journal_head(&self) -> crate::Result<u64> {
        if let Some(volatile) = &self.volatile {
            return Ok(volatile
                .lock()
                .map_err(|_| crate::Error::ControlUnavailable)?
                .head());
        }
        Ok(self.owner.lock().await.journal_head().await)
    }
}

struct VolatileProcess {
    process: Process,
}

#[async_trait]
impl ProcessOwner for VolatileProcess {
    fn process_projection(&self) -> Process {
        self.process.clone()
    }

    async fn write(&mut self, path: &str, value: Value) -> crate::Result<Change> {
        self.process.write(path, value)
    }

    async fn remove(&mut self, path: &str) -> crate::Result<Change> {
        self.process.remove(path)
    }

    async fn exec(
        &mut self,
        path: &str,
        input: Value,
        ports: Option<&Ports>,
    ) -> crate::Result<Activation> {
        match ports {
            Some(ports) => {
                let context = Arc::new(Mutex::new(self.process.clone()));
                let prepared = self
                    .process
                    .prepare_exec_with_ports(path, input, ports, context)
                    .await?;
                Ok(self.process.commit_prepared(prepared))
            }
            None => self.process.exec(path, input),
        }
    }

    async fn enqueue_inbox(&mut self, value: Value) -> crate::Result<Change> {
        self.process.enqueue_inbox(value)
    }

    async fn acknowledge_inbox(&mut self, expected: &Value) -> crate::Result<Change> {
        self.process.acknowledge_inbox(expected)
    }

    async fn append_event_acknowledging_inbox(
        &mut self,
        _request: EventRequest,
        _expected: &Value,
    ) -> Result<(Event, Change), EventLogError> {
        Err(EventLogError::InvalidAppend {
            detail: "volatile processes acknowledge after the turn".into(),
        })
    }

    async fn attach_mount(&mut self, name: String, mount: Mount) -> crate::Result<Change> {
        self.process.attach_mount(name, mount)
    }

    async fn initialize_thread_state(&mut self, value: Value) -> crate::Result<Change> {
        self.process.initialize_thread_state(value)
    }

    async fn replace_thread_state(&mut self, value: Value) -> crate::Result<Change> {
        self.process.replace_thread_state(value)
    }

    async fn replace_ports(&mut self, value: Value) -> crate::Result<Change> {
        self.process.replace_ports(value)
    }

    async fn import_thread_events(&self, _events: &[Event]) -> crate::Result<()> {
        Err(crate::Error::PersistenceUnavailable)
    }

    async fn recent_thread_events(
        &self,
        _session_id: SessionId,
        _limit: usize,
    ) -> crate::Result<Vec<Event>> {
        Err(crate::Error::PersistenceUnavailable)
    }

    async fn recent_thread_messages(
        &self,
        _session_id: SessionId,
        _limit: usize,
    ) -> crate::Result<Vec<Event>> {
        Err(crate::Error::PersistenceUnavailable)
    }

    async fn continues_thread_history(&self, _session_id: SessionId) -> crate::Result<bool> {
        Ok(false)
    }

    async fn read_journal(&self, _after: u64, _limit: usize) -> crate::Result<Vec<JournalEntry>> {
        // Volatile journals live in the hub; see `ProcessJournal`.
        Err(crate::Error::PersistenceUnavailable)
    }

    async fn journal_head(&self) -> u64 {
        0
    }
}

struct PersistedProcess<H> {
    handle: H,
}

#[async_trait]
impl<H> ProcessOwner for PersistedProcess<H>
where
    H: DurableProcessHandle + 'static,
{
    fn process_projection(&self) -> Process {
        self.handle.process_projection()
    }

    async fn write(&mut self, path: &str, value: Value) -> crate::Result<Change> {
        self.handle.write(path, value).await
    }

    async fn remove(&mut self, path: &str) -> crate::Result<Change> {
        self.handle.remove(path).await
    }

    async fn exec(
        &mut self,
        path: &str,
        input: Value,
        ports: Option<&Ports>,
    ) -> crate::Result<Activation> {
        match ports {
            Some(ports) => self.handle.exec_with_ports(path, input, ports).await,
            None => self.handle.exec(path, input).await,
        }
    }

    async fn enqueue_inbox(&mut self, value: Value) -> crate::Result<Change> {
        self.handle.enqueue_inbox(value).await
    }

    async fn acknowledge_inbox(&mut self, expected: &Value) -> crate::Result<Change> {
        self.handle.acknowledge_inbox(expected).await
    }

    async fn append_event_acknowledging_inbox(
        &mut self,
        request: EventRequest,
        expected: &Value,
    ) -> Result<(Event, Change), EventLogError> {
        self.handle
            .append_event_acknowledging_inbox(request, expected)
            .await
    }

    async fn attach_mount(&mut self, name: String, mount: Mount) -> crate::Result<Change> {
        self.handle.attach_mount(name, mount).await
    }

    async fn initialize_thread_state(&mut self, value: Value) -> crate::Result<Change> {
        self.handle.initialize_thread_state(value).await
    }

    async fn replace_thread_state(&mut self, value: Value) -> crate::Result<Change> {
        self.handle.replace_thread_state(value).await
    }

    async fn replace_ports(&mut self, value: Value) -> crate::Result<Change> {
        self.handle.replace_ports(value).await
    }

    async fn import_thread_events(&self, events: &[Event]) -> crate::Result<()> {
        self.handle.import_thread_events(events).await
    }

    async fn recent_thread_events(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> crate::Result<Vec<Event>> {
        self.handle.recent_thread_events(session_id, limit).await
    }

    async fn recent_thread_messages(
        &self,
        session_id: SessionId,
        limit: usize,
    ) -> crate::Result<Vec<Event>> {
        self.handle.recent_thread_messages(session_id, limit).await
    }

    async fn continues_thread_history(&self, session_id: SessionId) -> crate::Result<bool> {
        self.handle.continues_thread_history(session_id).await
    }

    async fn read_journal(&self, after: u64, limit: usize) -> crate::Result<Vec<JournalEntry>> {
        self.handle.read_journal(after, limit).await
    }

    async fn journal_head(&self) -> u64 {
        self.handle.journal_head().await
    }
}

impl Svit {
    /// Starts one process and loop definition around `id`.
    pub fn builder(id: impl Into<String>) -> crate::Result<SvitBuilder> {
        Ok(SvitBuilder {
            process: Process::builder(id)?,
            reasoning: ReasoningLoopBuilder::detached(),
        })
    }

    /// Configures a runnable Svit around a restored or forked process.
    pub fn resume(process: Process) -> SvitResumeBuilder {
        SvitResumeBuilder {
            reasoning: ReasoningLoopBuilder::new(process),
        }
    }

    /// Configures a runnable Svit around an adapter-owned durable process.
    pub fn persisted(handle: impl DurableProcessHandle + 'static) -> SvitResult<SvitResumeBuilder> {
        Ok(SvitResumeBuilder {
            reasoning: ReasoningLoopBuilder::persisted(handle)?,
        })
    }

    fn from_reasoning(reasoning: ReasoningLoop) -> Self {
        let process = reasoning.process();
        let session_id = reasoning.session_id;
        let ports = reasoning.ports.clone();
        let (command_sender, command_receiver) = mpsc::unbounded_channel();
        let (outbox_sender, _) = broadcast::channel(64);
        let event_sender = process.event_sender();
        Self {
            reasoning: Some(reasoning),
            process,
            session_id,
            inbox_state: Arc::new(AsyncMutex::new(InboxState { accepting: true })),
            command_sender,
            command_receiver: Some(command_receiver),
            outbox_sender,
            ports,
            event_sender,
            task: None,
        }
    }

    /// Returns a cloneable handle to the durable process inbox.
    pub fn inbox(&self) -> Inbox {
        Inbox {
            process: self.process.clone(),
            state: self.inbox_state.clone(),
            command_sender: self.command_sender.clone(),
        }
    }

    /// Opens a cursor over this Svit's journal from its first retained entry.
    ///
    /// The journal orders every commit and canonical reasoning event of this
    /// process. Prefer it to [`Svit::events`] and [`Svit::outbox`]: a cursor
    /// never lags and resumes from any position.
    pub fn journal(&self) -> Journal {
        self.journal_after(0)
    }

    /// Opens a cursor positioned at the current end of the journal, so it
    /// returns only entries recorded from now on.
    pub async fn journal_tail(&self) -> SvitResult<Journal> {
        let head = self.process.journal_source().journal_head().await?;
        Ok(self.journal_after(head))
    }

    /// Opens a cursor that returns entries after `position`.
    pub fn journal_after(&self, position: u64) -> Journal {
        Journal::new(
            self.process.journal_source(),
            &self.process.journal,
            position,
        )
    }

    /// Subscribes to completed turns from this process lifetime.
    pub fn outbox(&self) -> Outbox {
        Outbox {
            receiver: self.outbox_sender.subscribe(),
        }
    }

    /// Subscribes to commit notifications and sanitized terminal failures.
    pub fn events(&self) -> Events {
        Events {
            receiver: self.event_sender.subscribe(),
        }
    }

    /// Starts the Everruns loop as an independent Tokio task.
    pub fn start(&mut self) -> SvitResult<()> {
        if self.task.is_some() || self.command_receiver.is_none() {
            return Err(SvitError::AlreadyStarted);
        }
        let reasoning = self.reasoning.take().ok_or(SvitError::AlreadyStarted)?;
        let receiver = self
            .command_receiver
            .take()
            .ok_or(SvitError::AlreadyStarted)?;
        let outbox = self.outbox_sender.clone();
        let events = self.event_sender.clone();
        let inbox_state = self.inbox_state.clone();
        let journal = self.process.journal.clone();
        journal.set_loop_state(LoopState::Open);
        self.task = Some(tokio::spawn(async move {
            let result = run_process_loop(reasoning, receiver, outbox).await;
            inbox_state.lock().await.accepting = false;
            match &result {
                Ok(_) => journal.set_loop_state(LoopState::Stopped),
                Err(error) => {
                    // THREAT[TM-INF-001]: Operational subscribers receive the
                    // same bounded diagnostic surface as other runtime callers.
                    let diagnostic = crate::error::sanitize_diagnostic(error);
                    journal.set_loop_state(LoopState::Failed(diagnostic.clone()));
                    let _ = events.send(SvitEvent::Failed(diagnostic));
                }
            }
            result
        }));
        Ok(())
    }

    /// Seals the inbox, drains committed messages, and waits for the loop.
    pub async fn block(&mut self) -> SvitResult<()> {
        let task = self.task.take().ok_or(SvitError::NotStarted)?;
        {
            let mut state = self.inbox_state.lock().await;
            state.accepting = false;
            let _ = self.command_sender.send(RuntimeCommand::Stop);
        }
        self.reasoning = Some(task.await.map_err(|_| SvitError::TaskFailed)??);
        Ok(())
    }

    /// Returns the durable conversation projection.
    pub fn messages(&self) -> SvitResult<&[Message]> {
        self.reasoning
            .as_ref()
            .map(ReasoningLoop::messages)
            .ok_or(SvitError::AlreadyStarted)
    }

    /// Reads a bounded window of the newest durable conversation messages.
    pub async fn recent_messages(&self, limit: usize) -> SvitResult<Vec<Message>> {
        let events = self
            .process
            .recent_thread_messages(self.session_id, limit)
            .await?;
        Ok(events.iter().filter_map(message_from_event).collect())
    }

    /// Reads a bounded window of the newest canonical reasoning events.
    ///
    /// Event history is host infrastructure rather than serialized `/thread`
    /// state, so this never grows process snapshots or startup work.
    pub async fn recent_events(&self, limit: usize) -> SvitResult<Vec<Event>> {
        Ok(self
            .process
            .recent_thread_events(self.session_id, limit)
            .await?)
    }

    /// Returns the highest event sequence this Svit no longer retains.
    ///
    /// Zero means the complete canonical history is retained.
    pub async fn retained_thread_events_from(&self) -> SvitResult<i32> {
        Ok(self
            .process
            .retained_thread_events_from(self.session_id)
            .await?)
    }

    /// Returns the highest event sequence a compaction checkpoint replaced.
    ///
    /// This is the largest boundary [`Svit::cut_thread_events`] accepts, so a
    /// host schedules retention against it instead of guessing.
    pub async fn compacted_thread_events_through(&self) -> SvitResult<i32> {
        Ok(self
            .process
            .compacted_thread_events_through(self.session_id)
            .await?)
    }

    /// Reclaims every canonical event at or below `through_sequence`.
    ///
    /// Canonical history is append-only, so a long-lived Svit needs an explicit
    /// retention boundary to stay bounded. Reclaiming is host policy: a turn
    /// never removes history on its own. The call fails closed when the
    /// boundary is outside the committed range, is not already replaced by a
    /// compaction checkpoint, or is inherited by a fork.
    ///
    /// Volatile and durable Svit instances enforce the same rules; only the
    /// storage that is reclaimed differs.
    ///
    /// ```no_run
    /// # async fn example(svit: &mut svit::Svit) -> svit::SvitResult<()> {
    /// let compacted = svit.compacted_thread_events_through().await?;
    /// if compacted > 0 {
    ///     let cut = svit.cut_thread_events(compacted).await?;
    ///     println!("reclaimed {} events", cut.removed_events());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn cut_thread_events(&self, through_sequence: i32) -> SvitResult<ThreadHistoryCut> {
        Ok(self
            .process
            .cut_thread_events(self.session_id, through_sequence)
            .await?)
    }

    /// Returns the process identifier.
    pub fn id(&self) -> SvitResult<ProcessId> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .id()
            .clone())
    }

    /// Returns the current committed process version.
    pub fn version(&self) -> SvitResult<u64> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .version())
    }

    /// Returns the configured process limits.
    pub fn limits(&self) -> SvitResult<Limits> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .limits()
            .clone())
    }

    /// Discovers immediate children under a process path.
    pub fn discover(&self, path: &str) -> SvitResult<Vec<String>> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .discover(path)?)
    }

    /// Reads one owned value from the process, resolving mounts lazily.
    pub fn read(&self, path: &str) -> SvitResult<Option<Value>> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .read(path)?)
    }

    /// Returns the facts record describing one process or mount path.
    pub fn stat(&self, path: &str) -> SvitResult<Option<Value>> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .stat(path)?)
    }

    /// Attaches or replaces one mount provider on the running process.
    pub async fn attach_mount(
        &mut self,
        name: impl Into<String>,
        mount: Mount,
    ) -> SvitResult<Change> {
        Ok(self.process.attach_mount(name.into(), mount).await?)
    }

    /// Reads one owned value and its committed process version atomically.
    pub fn read_versioned(&self, path: &str) -> SvitResult<(Option<Value>, u64)> {
        let process = self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?;
        Ok((process.read(path)?, process.version()))
    }

    /// Commits a host write through the process path contract.
    pub async fn write(&mut self, path: &str, value: Value) -> SvitResult<Change> {
        Ok(self.process.write(path, value).await?)
    }

    /// Commits a host removal through the process path contract.
    pub async fn remove(&mut self, path: &str) -> SvitResult<Change> {
        Ok(self.process.remove(path).await?)
    }

    /// Executes one process script, including its host-attached port calls.
    pub async fn exec(&mut self, path: &str, input: Value) -> SvitResult<Activation> {
        Ok(self.process.exec(path, input, self.ports.as_ref()).await?)
    }

    /// Returns committed Lisp message intents from process state.
    pub fn message_intents(&self) -> SvitResult<Vec<MessageIntent>> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .outbox()?)
    }

    /// Snapshots process state and the durable reasoning thread together.
    pub fn snapshot(&self) -> SvitResult<Vec<u8>> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .snapshot()?)
    }

    /// Returns the current committed process root hash.
    pub fn root_hash(&self) -> SvitResult<String> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .root_hash())
    }

    /// Forks the complete state into an independently mutable child process.
    pub fn fork_process(&self, child_id: impl Into<String>) -> SvitResult<Process> {
        Ok(self
            .process
            .view
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .fork(child_id)?)
    }

    /// Returns completed child addresses created through `/ports/spawn`.
    pub fn child_ids(&self) -> Vec<ProcessId> {
        self.ports
            .as_ref()
            .map(Ports::child_ids)
            .unwrap_or_default()
    }

    /// Snapshots one completed child created through `/ports/spawn`.
    pub fn child_snapshot(&self, id: &ProcessId) -> SvitResult<Option<Vec<u8>>> {
        Ok(self
            .ports
            .as_ref()
            .map(|tools| tools.child_snapshot(id))
            .transpose()?
            .flatten())
    }
}

impl Outbox {
    /// Waits for the next completed message.
    pub async fn recv(&mut self) -> Result<Message, ObserveError> {
        self.receiver.recv().await.map_err(ObserveError::from)
    }

    /// Receives the next completed message without waiting.
    pub fn try_recv(&mut self) -> Result<Message, ObserveError> {
        self.receiver.try_recv().map_err(ObserveError::from)
    }
}

impl Events {
    /// Waits for the next operational event.
    pub async fn recv(&mut self) -> Result<SvitEvent, ObserveError> {
        self.receiver.recv().await.map_err(ObserveError::from)
    }

    /// Receives the next operational event without waiting.
    pub fn try_recv(&mut self) -> Result<SvitEvent, ObserveError> {
        self.receiver.try_recv().map_err(ObserveError::from)
    }
}

impl From<broadcast::error::RecvError> for ObserveError {
    fn from(error: broadcast::error::RecvError) -> Self {
        match error {
            broadcast::error::RecvError::Closed => Self::Closed,
            broadcast::error::RecvError::Lagged(count) => Self::Lagged(count),
        }
    }
}

impl From<broadcast::error::TryRecvError> for ObserveError {
    fn from(error: broadcast::error::TryRecvError) -> Self {
        match error {
            broadcast::error::TryRecvError::Empty => Self::Empty,
            broadcast::error::TryRecvError::Closed => Self::Closed,
            broadcast::error::TryRecvError::Lagged(count) => Self::Lagged(count),
        }
    }
}

impl Inbox {
    /// Atomically commits one message, then wakes the process loop.
    pub async fn send(&self, message: Message) -> SvitResult<()> {
        let state = self.state.lock().await;
        if !state.accepting {
            return Err(SvitError::InboxClosed);
        }
        let json = serde_json::to_value(message)
            .map_err(|error| SvitError::InvalidInbox(error.to_string()))?;
        let value = Value::from_json(json)?;
        self.process.enqueue_inbox(value).await?;
        self.command_sender
            .send(RuntimeCommand::Wake)
            .map_err(|_| SvitError::TaskFailed)?;
        drop(state);
        Ok(())
    }
}

async fn run_process_loop(
    mut reasoning: ReasoningLoop,
    mut commands: mpsc::UnboundedReceiver<RuntimeCommand>,
    outbox: broadcast::Sender<Message>,
) -> SvitResult<ReasoningLoop> {
    loop {
        let next = {
            let process = reasoning.process().view();
            process
                .lock()
                .map_err(|_| SvitError::ProcessUnavailable)?
                .inbox_front()?
                .cloned()
        };
        if let Some(value) = next {
            let message: Message = serde_json::from_value(value.to_json())
                .map_err(|error| SvitError::InvalidInbox(error.to_string()))?;
            reasoning.process().begin_turn_input(&value)?;
            let outcome = reasoning.run(message).await;
            let acknowledged = reasoning.process().finish_turn_input()?;
            outcome?;
            let response = reasoning
                .messages()
                .last()
                .filter(|message| message.role == MessageRole::Agent)
                .cloned()
                .ok_or(SvitError::MissingOutboxMessage)?;
            if !acknowledged {
                reasoning.process().acknowledge_inbox(&value).await?;
            }
            let _ = outbox.send(response);
            continue;
        }

        match commands.recv().await {
            Some(RuntimeCommand::Wake) => {}
            Some(RuntimeCommand::Stop) | None => return Ok(reasoning),
        }
    }
}

/// Projects one activation as the change its commit published.
fn activation_change(activation: &Activation) -> Change {
    Change::notification(activation.version, activation.changed.clone())
}

fn publish_committed(events: &broadcast::Sender<SvitEvent>, change: &Change) {
    let _ = events.send(SvitEvent::Committed(change.to_notification()));
}

/// Loop configuration for a restored or forked process.
pub struct SvitResumeBuilder {
    reasoning: ReasoningLoopBuilder,
}

impl SvitResumeBuilder {
    /// Adds optional host instructions to Svit's system prompt.
    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.reasoning = self.reasoning.instructions(instructions);
        self
    }

    /// Supplies the model and provider used by the reasoning loop.
    pub fn reasoner(mut self, reasoner: Reasoner) -> Self {
        self.reasoning = self.reasoning.reasoner(reasoner);
        self
    }

    /// Overrides Everruns' maximum reason/act iterations for one turn.
    ///
    /// Without this override, the configured Everruns host default applies.
    pub fn max_iterations(mut self, max_iterations: usize) -> Self {
        self.reasoning = self.reasoning.max_iterations(max_iterations);
        self
    }

    /// Installs host-provided `/ports` ports with explicit grants.
    pub fn ports(mut self, ports: Ports) -> Self {
        self.reasoning = self.reasoning.ports(ports);
        self
    }

    /// Reopens the process and resumes its durable reasoning thread.
    pub async fn build(self) -> SvitResult<Svit> {
        Ok(Svit::from_reasoning(self.reasoning.build().await?))
    }
}

/// Builder combining process definition and reasoning-loop configuration.
pub struct SvitBuilder {
    process: ProcessBuilder,
    reasoning: ReasoningLoopBuilder,
}

impl SvitBuilder {
    /// Adds initial process memory.
    pub fn memory(mut self, name: impl Into<String>, value: Value) -> Self {
        self.process = self.process.memory(name, value);
        self
    }

    /// Adds a named process script.
    pub fn library(mut self, name: impl Into<String>, script: Script) -> Self {
        self.process = self.process.library(name, script);
        self
    }

    /// Attaches a named virtual mount below `/mounts`.
    pub fn mount(mut self, name: impl Into<String>, mount: Mount) -> Self {
        self.process = self.process.mount(name, mount);
        self
    }

    /// Replaces process resource limits.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.process = self.process.limits(limits);
        self
    }

    /// Registers a typed process activation hook.
    pub fn hook(mut self, hook: impl ActivationHook + 'static) -> Self {
        self.process = self.process.hook(hook);
        self
    }

    /// Adds optional host instructions to Svit's system prompt.
    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.reasoning = self.reasoning.instructions(instructions);
        self
    }

    /// Supplies the model and provider used by the reasoning loop.
    pub fn reasoner(mut self, reasoner: Reasoner) -> Self {
        self.reasoning = self.reasoning.reasoner(reasoner);
        self
    }

    /// Overrides Everruns' maximum reason/act iterations for one turn.
    ///
    /// Without this override, the configured Everruns host default applies.
    pub fn max_iterations(mut self, max_iterations: usize) -> Self {
        self.reasoning = self.reasoning.max_iterations(max_iterations);
        self
    }

    /// Installs host-provided `/ports` ports with explicit grants.
    pub fn ports(mut self, ports: Ports) -> Self {
        self.reasoning = self.reasoning.ports(ports);
        self
    }

    /// Builds the process and its runnable loop as one Svit instance.
    pub async fn build(self) -> SvitResult<Svit> {
        let process = self.process.build()?;
        let reasoning = self.reasoning.with_process(process).build().await?;
        Ok(Svit::from_reasoning(reasoning))
    }
}

/// A running Everruns reasoning represented by one Svit process.
struct ReasoningLoop {
    process: ProcessState,
    runtime: InProcessRuntime,
    session_id: SessionId,
    messages: Vec<Message>,
    ports: Option<Ports>,
}

impl ReasoningLoop {
    /// Runs one turn in the process-owned thread.
    pub async fn run(&mut self, input: Message) -> SvitResult<TurnResult> {
        let result = self
            .runtime
            .run_turn(self.session_id, InputMessage::from_message(&input))
            .await?;
        self.messages = self.runtime.messages(self.session_id).await?;
        if !result.success {
            return Err(AgentLoopError::event(
                result
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("Everruns turn stopped: {:?}", result.stop_reason)),
            )
            .into());
        }
        if result.stop_reason == TurnStopReason::MaxTurnRequests {
            return Err(AgentLoopError::event(
                "maximum reason/act iterations reached before a final answer",
            )
            .into());
        }
        Ok(result)
    }

    /// Returns the conversation reconstructed from committed process events.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Returns a shared handle for host-side inspection of committed state.
    fn process(&self) -> ProcessState {
        self.process.clone()
    }
}

struct ReasoningLoopBuilder {
    process: Option<ProcessState>,
    instructions: Option<String>,
    reasoner: Option<Reasoner>,
    max_iterations: Option<usize>,
    ports: Option<Ports>,
}

impl ReasoningLoopBuilder {
    fn new(process: Process) -> Self {
        Self::detached().with_process(process)
    }

    fn detached() -> Self {
        Self {
            process: None,
            instructions: None,
            reasoner: None,
            max_iterations: None,
            ports: None,
        }
    }

    fn with_process(mut self, process: Process) -> Self {
        self.process = Some(ProcessState::volatile(process));
        self
    }

    fn persisted(handle: impl DurableProcessHandle + 'static) -> crate::Result<Self> {
        Ok(Self {
            process: Some(ProcessState::persisted(handle)?),
            ..Self::detached()
        })
    }

    fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    fn reasoner(mut self, reasoner: Reasoner) -> Self {
        self.reasoner = Some(reasoner);
        self
    }

    fn max_iterations(mut self, max_iterations: usize) -> Self {
        self.max_iterations = Some(max_iterations);
        self
    }

    fn ports(mut self, ports: Ports) -> Self {
        self.ports = Some(ports);
        self
    }

    async fn build(self) -> SvitResult<ReasoningLoop> {
        let process = self.process.ok_or(SvitError::MissingProcess)?;
        let reasoner = self.reasoner.ok_or(SvitError::MissingReasoner)?;
        let model = reasoner.model_spec();
        let provider = reasoner.provider().clone();
        let ports = self.ports;
        let initial_state = {
            let view = process.view();
            let process = view.lock().map_err(|_| SvitError::ProcessUnavailable)?;
            load_thread_state(&process).map_err(SvitError::from)?
        };
        let process_id = thread_process_id(&process)?;
        migrate_legacy_thread_state(&process, &process_id, initial_state.as_ref()).await?;
        let stored_state = {
            let view = process.view();
            let process = view.lock().map_err(|_| SvitError::ProcessUnavailable)?;
            load_thread_state(&process).map_err(SvitError::from)?
        };
        let instructions = self
            .instructions
            .or_else(|| {
                stored_state
                    .as_ref()
                    .and_then(|state| state.instructions.clone())
            })
            .filter(|instructions| !instructions.trim().is_empty());
        let system_prompt = compose_system_prompt(&process_id, instructions.as_deref());
        let session_id = match stored_state.as_ref() {
            None => SessionId::new(),
            Some(state) if !is_process_fork(&process)? => state.session_id,
            Some(state) if process.continues_thread_history(state.session_id).await? => {
                state.session_id
            }
            // A process-only fork carries no event-log authority. Starting a
            // fresh session prevents a reused session ID from naming an empty
            // or unrelated history; durable forks retain their immutable prefix.
            Some(_) => SessionId::new(),
        };
        let port_catalog = ports
            .as_ref()
            .map(Ports::catalog)
            .unwrap_or_else(|| json!({}));
        // THREAT[TM-CAP-005]: `/ports` is refreshed from current host
        // configuration before Everruns can run a turn. Durable owners commit
        // both this projection and thread initialization before publication.
        process
            .replace_ports(Value::from_json(port_catalog)?)
            .await?;
        initialize_thread_state_from(
            &process,
            &process_id,
            session_id,
            instructions.as_deref(),
            &system_prompt,
            stored_state.as_ref(),
        )
        .await?;

        let capability = ProcessCapability {
            process: process.clone(),
            ports: ports.clone(),
        };
        let capability_config = CapabilityRef::new(PROCESS_CAPABILITY_ID);
        let compaction_config = CapabilityRef::new("compaction").config(json!({
            "strategy": "auto",
            "proactive": true,
            "budget_percent": 0.85,
        }));
        let event_log = Arc::new(ProcessEventLog::seeded(
            process.clone(),
            stored_state.as_ref(),
        )?);
        let backends = HostBackends::in_memory()
            .with_event_log(event_log)
            .with_event_sink(Arc::new(SvitEventSink {
                sender: process.event_sender(),
            }))
            .with_compaction_checkpoint_store(process.compaction_checkpoints.clone());
        let mut drivers = DriverRegistry::new();
        drivers.register_provider(provider)?;
        // Svit is an advanced Everruns host because it owns both the execution
        // surface and canonical event log. HostComposition selects the only
        // capability and provider driver exposed to this loop; HostBackends
        // separately installs the process-backed EventLog used for replay.
        let host_composition = HostComposition::builder()
            .capability(capability)
            .capability(everruns_core::builtins::CompactionCapability)
            .driver_registry(drivers)
            .build();
        let max_iterations = self.max_iterations;
        let runtime = InProcessRuntimeBuilder::new()
            .host_composition(host_composition)
            .single_session(|session| {
                let session = session
                    .harness(process_id.as_str(), &system_prompt)
                    .agent(process_id.as_str(), &system_prompt)
                    .session_id(session_id)
                    .harness_capability(capability_config.clone())
                    .agent_capability(capability_config.clone())
                    .session_capability(capability_config)
                    .harness_capability(compaction_config.clone())
                    .agent_capability(compaction_config.clone())
                    .session_capability(compaction_config);
                match max_iterations {
                    Some(max_iterations) => session
                        .agent_max_iterations(max_iterations)
                        .session_max_iterations(max_iterations),
                    // Everruns owns loop policy. Svit forwards an explicit
                    // embedding-host iteration limit without redefining it.
                    None => session,
                }
            })
            .backends(backends)
            .model_spec(model)
            .build()
            .await?;
        Ok(ReasoningLoop {
            process,
            runtime,
            session_id,
            messages: Vec::new(),
            ports,
        })
    }
}

fn compose_system_prompt(process_id: &ProcessId, instructions: Option<&str>) -> String {
    let base = format!(
        "{SVIT_SYSTEM_PROMPT}\n\nProcess address: {}",
        process_id.as_str()
    );
    match instructions {
        Some(instructions) => {
            format!("{base}\n\n<instructions>\n{instructions}\n</instructions>")
        }
        None => base,
    }
}

#[derive(Clone)]
struct ProcessCapability {
    process: ProcessState,
    ports: Option<Ports>,
}

#[async_trait]
impl Capability for ProcessCapability {
    fn id(&self) -> &str {
        PROCESS_CAPABILITY_ID
    }

    fn name(&self) -> &str {
        "Svit process"
    }

    fn description(&self) -> &str {
        "Typed access to the owning Svit process"
    }

    async fn system_prompt_contribution(
        &self,
        _context: &SystemPromptContext,
        _config: &serde_json::Value,
    ) -> Option<String> {
        let mut contribution =
            "Your durable thread and workspace belong to one Svit process. Use absolute paths \
             with discover, read, stat, write, remove, and exec. Reusable Lisp scripts live \
             under /lib: write a source/documentation record there, then call exec with its \
             path when the operation is reusable. For a one-off operation, provide source \
             directly to exec; either form can call ports and write durable state. Discover host ports under \
             /ports and invoke them from Svit Lisp with port-call; reduce a large port \
             response with jq before writing or returning its small result. External resources \
             appear under /mounts and are resolved one node at a time: discover a mount \
             directory, stat a node to learn its kind, granted access, and locality (cache, \
             local, or remote), then read the leaf you need. /thread contains bounded \
             host-managed session metadata; canonical conversation history is not mutable \
             process memory."
                .to_owned();
        if self.ports.is_some() {
            contribution.push_str(
                " Ports are listed under /ports and invoked only through Svit Lisp port-call.",
            );
        }
        Some(contribution)
    }

    fn tools(&self) -> Vec<Box<dyn Tool>> {
        process_tools(self)
            .into_iter()
            .map(|tool| Box::new(tool) as Box<dyn Tool>)
            .collect()
    }
}

fn process_tools(capability: &ProcessCapability) -> Vec<FunctionTool> {
    let discover_process = capability.process.clone();
    let discover = FunctionTool::new(
        "discover",
        "List immediate child names under a Svit process path.",
        json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
        move |arguments| {
            let process = discover_process.clone();
            async move {
                let path = arguments["path"].as_str().unwrap_or_default();
                let view = process.view();
                let Ok(process) = view.lock() else {
                    return tool_error("Svit process lock is unavailable");
                };
                match process.discover(path) {
                    Ok(entries) => tool_json(json!({"path": path, "entries": entries})),
                    Err(error) => tool_error(error.to_string()),
                }
            }
        },
    );

    let read_process = capability.process.clone();
    let read = FunctionTool::new(
        "read",
        "Read a value from the Svit process tree by absolute path.",
        json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
        move |arguments| {
            let process = read_process.clone();
            async move {
                let path = arguments["path"].as_str().unwrap_or_default();
                let view = process.view();
                let Ok(process) = view.lock() else {
                    return tool_error("Svit process lock is unavailable");
                };
                match process.read(path) {
                    Ok(value) => tool_json(json!({
                        "path": path,
                        "value": value.map(|value| value.to_json()),
                        "version": process.version(),
                    })),
                    Err(error) => tool_error(error.to_string()),
                }
            }
        },
    );

    let stat_process = capability.process.clone();
    let stat = FunctionTool::new(
        "stat",
        "Describe one Svit process or mount path: kind, granted access, \
         locality (cache, local, or remote), and source facts. Use it before \
         reading an unfamiliar mount node.",
        json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
        move |arguments| {
            let process = stat_process.clone();
            async move {
                let path = arguments["path"].as_str().unwrap_or_default();
                let view = process.view();
                let Ok(process) = view.lock() else {
                    return tool_error("Svit process lock is unavailable");
                };
                match process.stat(path) {
                    Ok(value) => tool_json(json!({
                        "path": path,
                        "value": value.map(|value| value.to_json()),
                    })),
                    Err(error) => tool_error(error.to_string()),
                }
            }
        },
    );

    let exec_process = capability.process.clone();
    let ports = capability.ports.clone();
    let exec = FunctionTool::new(
        "exec",
        "Execute Svit Lisp through the interpreter. Use a /lib path for reusable scripts, or \
         provide source for a one-off script; both forms may call ports and write durable state. \
         Source must define `main(input)`. Inside Lisp, \
         use `(port-call \"name\" input)` for a host integration, `(exec \"/lib/name\" input)` \
         for another script, `(jq filter value)` for JSON transformation, and `(search path pattern)` \
         for process-tree search.",
        json!({
            "type": "object",
            "properties": {"source": {"type": "string"}, "path": {"type": "string"}, "input": {}},
            "required": ["input"]
        }),
        move |arguments| {
            let process = exec_process.clone();
            let ports = ports.clone();
            async move {
                let target = if let Some(source) = arguments["source"].as_str() {
                    crate::process::inline_script_path(source)
                } else {
                    let path = arguments["path"].as_str().unwrap_or_default();
                    if path.strip_prefix("/lib/").is_none() {
                        return tool_error("exec requires source or a /lib path");
                    }
                    path.into()
                };
                execute_script(
                    &process,
                    &target,
                    arguments["input"].clone(),
                    ports.as_ref(),
                )
                .await
            }
        },
    );

    let write_process = capability.process.clone();
    let write = FunctionTool::new(
        "write",
        "Transactionally write process memory or one named reusable Svit Lisp script. A /lib \
         value is \
         `{\"source\": \"(define (main input) ...)\", \"documentation\": \"...\"}`. \
         Scripts invoke host ports with `(port-call \"name\" input)` and compose /lib scripts \
         with `(exec \"/lib/name\" input)`, with the path first.",
        json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "value": {}},
            "required": ["path", "value"]
        }),
        move |arguments| {
            let process = write_process.clone();
            async move {
                let Some(path) = arguments["path"].as_str() else {
                    return tool_error("path must be text");
                };
                let value = match Value::from_json(arguments["value"].clone()) {
                    Ok(value) => value,
                    Err(error) => return tool_error(error.to_string()),
                };
                match process.write(path, value).await {
                    Ok(change) => tool_json(json!({
                        "path": path,
                        "version": change.version(),
                        "changed": change.paths(),
                    })),
                    Err(error) => tool_error(error.to_string()),
                }
            }
        },
    );

    let remove_process = capability.process.clone();
    let remove = FunctionTool::new(
        "remove",
        "Transactionally remove process memory or one named script.",
        json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }),
        move |arguments| {
            let process = remove_process.clone();
            async move {
                let Some(path) = arguments["path"].as_str() else {
                    return tool_error("path must be text");
                };
                match process.remove(path).await {
                    Ok(change) => tool_json(json!({
                        "path": path,
                        "version": change.version(),
                        "changed": change.paths(),
                    })),
                    Err(error) => tool_error(error.to_string()),
                }
            }
        },
    );

    vec![discover, read, stat, write, remove, exec]
}

async fn execute_script(
    process: &ProcessState,
    path: &str,
    input: JsonValue,
    ports: Option<&Ports>,
) -> ToolExecutionResult {
    let input = match Value::from_json(input) {
        Ok(input) => input,
        Err(error) => return tool_error(error.to_string()),
    };
    let activation = match process.exec(path, input, ports).await {
        Ok(activation) => activation,
        Err(error) => return tool_error(error.to_string()),
    };
    let messages = activation
        .messages
        .iter()
        .map(|message| {
            json!({
                "id": message.message_id,
                "to": message.to.as_str(),
                "body": message.body.to_json(),
            })
        })
        .collect::<Vec<_>>();
    tool_json(json!({
        "output": activation.output.to_json(),
        "version": activation.version,
        "messages": messages,
    }))
}

#[derive(Clone)]
// Svit owns the EventLog composition boundary, while the selected process
// adapter owns paged storage. Canonical events are deliberately not copied
// into the materialized process memory tree.
struct ProcessEventLog {
    process: ProcessState,
}

impl ProcessEventLog {
    #[cfg(test)]
    fn new(process: ProcessState) -> Self {
        Self { process }
    }

    fn seeded(process: ProcessState, _state: Option<&ThreadState>) -> SvitResult<Self> {
        Ok(Self { process })
    }
}

#[async_trait]
impl EventReader for ProcessEventLog {
    async fn read_page(&self, request: EventReadRequest) -> Result<EventPage, EventLogError> {
        self.process.event_log.read_page(request).await
    }
}

impl ProcessEventLog {
    fn admit(&self, request: &EventRequest) -> Result<(), EventLogError> {
        if request.is_ephemeral() {
            return Err(EventLogError::InvalidAppend {
                detail: "ephemeral events are sink-only".into(),
            });
        }
        let (state, limits) = {
            let view = self.process.view();
            let process = view.lock().map_err(|_| EventLogError::Backend {
                detail: "Svit process lock is unavailable".into(),
            })?;
            (
                load_thread_state(&process).map_err(event_log_corruption)?,
                process.limits().clone(),
            )
        };
        if state.as_ref().map(|state| state.session_id) != Some(request.session_id) {
            return Err(EventLogError::InvalidAppend {
                detail: "event belongs to a different Everruns session".into(),
            });
        }
        // THREAT[TM-DOS-003]: Model and tool payloads enter the durable event
        // stream only through bounded Svit value validation, exactly as they
        // did when the same messages were committed inside process memory.
        validate_event_payload(&request.data, &limits)
    }
}

#[async_trait]
impl EventLog for ProcessEventLog {
    async fn append(&self, request: EventRequest) -> Result<Event, EventLogError> {
        self.admit(&request)?;
        let event = match self.process.acknowledged_by(&request)? {
            Some(expected) => {
                self.process
                    .append_acknowledging_input(request, expected)
                    .await?
            }
            None => self.process.event_log.append(request).await?,
        };
        self.process.journal.record_event(&event);
        Ok(event)
    }

    async fn append_conditional(
        &self,
        request: EventRequest,
        expected_last_sequence: Option<i32>,
    ) -> Result<Event, EventLogError> {
        self.admit(&request)?;
        let event = self
            .process
            .event_log
            .append_conditional(request, expected_last_sequence)
            .await?;
        self.process.journal.record_event(&event);
        Ok(event)
    }

    fn durability(&self) -> EventDurability {
        self.process.event_log.durability()
    }
}

#[derive(Clone)]
struct ThreadState {
    session_id: SessionId,
    process_id: Option<ProcessId>,
    instructions: Option<String>,
    system_prompt: String,
    legacy_events: Option<Vec<Event>>,
}

#[cfg(test)]
async fn initialize_thread_state(
    process: &ProcessState,
    session_id: SessionId,
    instructions: Option<&str>,
    system_prompt: &str,
) -> SvitResult<()> {
    let state = {
        let view = process.view();
        let process = view.lock().map_err(|_| SvitError::ProcessUnavailable)?;
        load_thread_state(&process).map_err(SvitError::from)?
    };
    initialize_thread_state_from(
        process,
        &thread_process_id(process)?,
        session_id,
        instructions,
        system_prompt,
        state.as_ref(),
    )
    .await
}

async fn initialize_thread_state_from(
    process: &ProcessState,
    process_id: &ProcessId,
    session_id: SessionId,
    instructions: Option<&str>,
    system_prompt: &str,
    state: Option<&ThreadState>,
) -> SvitResult<()> {
    match state {
        Some(state)
            if state.process_id.as_ref() == Some(process_id)
                && state.instructions.as_deref() == instructions
                && state.system_prompt == system_prompt =>
        {
            Ok(())
        }
        Some(_) => {
            let value = thread_state_value(session_id, process_id, instructions, system_prompt)
                .map_err(SvitError::from)?;
            process.replace_thread_state(value).await?;
            Ok(())
        }
        None => {
            let value = thread_state_value(session_id, process_id, instructions, system_prompt)
                .map_err(SvitError::from)?;
            process.initialize_thread_state(value).await?;
            Ok(())
        }
    }
}

async fn migrate_legacy_thread_state(
    process: &ProcessState,
    process_id: &ProcessId,
    state: Option<&ThreadState>,
) -> SvitResult<()> {
    let Some(state) = state else {
        return Ok(());
    };
    let Some(legacy_events) = state.legacy_events.as_deref() else {
        return Ok(());
    };

    // The adapter imports the complete canonical prefix atomically and treats
    // an identical existing row as success, so crash recovery cannot duplicate
    // the former materialized history.
    process.import_thread_events(legacy_events).await?;
    let bounded = thread_state_value(
        state.session_id,
        process_id,
        state.instructions.as_deref(),
        &state.system_prompt,
    )
    .map_err(SvitError::from)?;
    process.replace_thread_state(bounded).await?;
    Ok(())
}

fn event_request_from(event: &Event) -> EventRequest {
    EventRequest {
        event_type: event.event_type.clone(),
        ts: event.ts,
        session_id: event.session_id,
        context: event.context.clone(),
        data: event.data.clone(),
        metadata: event.metadata.clone(),
        tags: event.tags.clone(),
    }
}

fn load_thread_state(process: &Process) -> EverrunsResult<Option<ThreadState>> {
    let Some(value) = process.read(THREAD_STATE_PATH).map_err(event_error)? else {
        return Ok(None);
    };
    if matches!(value, Value::Null) {
        return Ok(None);
    }
    let json = value.to_json();
    let format = json
        .get("format")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| event_error("missing /thread format"))?;
    if !matches!(
        format,
        THREAD_STATE_FORMAT | PREVIOUS_THREAD_STATE_FORMAT | LEGACY_THREAD_STATE_FORMAT
    ) {
        return Err(event_error("invalid /thread format"));
    }
    let session_id = json
        .get("session_id")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| event_error("missing /thread session_id"))?
        .parse()
        .map_err(event_error)?;
    let process_id = match (format, json.get("process_id")) {
        (THREAD_STATE_FORMAT, Some(JsonValue::String(process_id))) => {
            Some(ProcessId::new(process_id.clone()).map_err(event_error)?)
        }
        (THREAD_STATE_FORMAT, _) => return Err(event_error("missing /thread process_id")),
        (_, Some(JsonValue::String(process_id))) => {
            Some(ProcessId::new(process_id.clone()).map_err(event_error)?)
        }
        _ => None,
    };
    let system_prompt = json
        .get("system_prompt")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| event_error("missing /thread system_prompt"))?
        .to_owned();
    let instructions = match json.get("instructions") {
        Some(JsonValue::String(instructions)) => Some(instructions.clone()),
        Some(JsonValue::Null) => None,
        _ => return Err(event_error("invalid /thread instructions")),
    };
    let legacy_events = if format == LEGACY_THREAD_STATE_FORMAT {
        let messages: Vec<Message> = serde_json::from_value(
            json.get("messages")
                .cloned()
                .ok_or_else(|| event_error("missing legacy /thread messages"))?,
        )
        .map_err(event_error)?;
        let events: Vec<Event> = serde_json::from_value(
            json.get("events")
                .cloned()
                .ok_or_else(|| event_error("missing legacy /thread events"))?,
        )
        .map_err(event_error)?;
        validate_thread_events(session_id, &events)?;
        let derived = messages_from_events(&events);
        if serde_json::to_value(&messages).map_err(event_error)?
            != serde_json::to_value(&derived).map_err(event_error)?
        {
            return Err(event_error(
                "legacy /thread messages do not match the Everruns event projection",
            ));
        }
        Some(events)
    } else {
        if json.get("events").is_some() || json.get("messages").is_some() {
            return Err(event_error(
                "bounded /thread metadata contains materialized history",
            ));
        }
        None
    };
    Ok(Some(ThreadState {
        session_id,
        process_id,
        instructions,
        system_prompt,
        legacy_events,
    }))
}

fn validate_thread_events(session_id: SessionId, events: &[Event]) -> EverrunsResult<()> {
    // THREAT[TM-AUD-001]: The process-backed EventLog accepts only one
    // session with unique IDs and a contiguous canonical sequence.
    let mut event_ids = HashSet::with_capacity(events.len());
    for (index, event) in events.iter().enumerate() {
        if event.session_id != session_id {
            return Err(event_error(
                "Svit thread state contains an event for another session",
            ));
        }
        let expected = i32::try_from(index + 1)
            .map_err(|_| event_error("Everruns event sequence limit exceeded"))?;
        if event.sequence != Some(expected) {
            return Err(event_error("Svit thread event sequence is invalid"));
        }
        if !event_ids.insert(event.id) {
            return Err(event_error("Svit thread event ID is duplicated"));
        }
    }
    Ok(())
}

fn thread_state_value(
    session_id: SessionId,
    process_id: &ProcessId,
    instructions: Option<&str>,
    system_prompt: &str,
) -> EverrunsResult<Value> {
    // THREAT[TM-AUD-001]: `/thread` is bounded host metadata. Canonical event
    // history remains in the paged EventLog selected by the Svit owner.
    let value = Value::from_json(json!({
        "format": THREAD_STATE_FORMAT,
        "session_id": session_id.to_string(),
        "process_id": process_id.as_str(),
        "instructions": instructions,
        "system_prompt": system_prompt,
    }))
    .map_err(event_error)?;
    Ok(value)
}

fn thread_process_id(process: &ProcessState) -> SvitResult<ProcessId> {
    Ok(process
        .view()
        .lock()
        .map_err(|_| SvitError::ProcessUnavailable)?
        .id()
        .clone())
}

fn is_process_fork(process: &ProcessState) -> SvitResult<bool> {
    Ok(matches!(
        process
            .view()
            .lock()
            .map_err(|_| SvitError::ProcessUnavailable)?
            .read("/system/lineage/parent")?,
        Some(Value::String(_))
    ))
}

fn messages_from_events(events: &[Event]) -> Vec<Message> {
    events.iter().filter_map(message_from_event).collect()
}

/// Validates the guest-visible payload of one canonical event against the
/// process limits.
///
/// Canonical events carry model and tool output that Svit later projects back
/// as process-visible messages, so the same bounded value validation that
/// guards process memory guards the event stream. Host-only correlation
/// events carry no guest payload and pass through unchanged.
fn validate_event_payload(data: &EventData, limits: &Limits) -> Result<(), EventLogError> {
    let payload = match data {
        EventData::InputMessage(data) => serde_json::to_value(&data.message),
        EventData::OutputMessageCompleted(data) => serde_json::to_value(&data.message),
        EventData::ToolCompleted(data) => serde_json::to_value(data),
        _ => return Ok(()),
    }
    .map_err(|error| EventLogError::InvalidAppend {
        detail: error.to_string(),
    })?;
    let value = Value::from_json(payload).map_err(invalid_event_payload)?;
    value.validate(limits, false).map_err(invalid_event_payload)
}

fn invalid_event_payload(error: crate::Error) -> EventLogError {
    EventLogError::InvalidAppend {
        detail: crate::error::sanitize_diagnostic(&error),
    }
}

pub(crate) fn message_from_event(event: &Event) -> Option<Message> {
    match &event.data {
        EventData::InputMessage(data) => Some(data.message.clone()),
        EventData::OutputMessageCompleted(data) => Some(data.message.clone()),
        EventData::ToolCompleted(data) => Some(tool_completed_to_message(event, data)),
        _ => None,
    }
}

fn tool_completed_to_message(event: &Event, data: &ToolCompletedData) -> Message {
    let mut images = Vec::new();
    let result = data.result.as_ref().map(|parts| {
        for part in parts {
            if let ContentPart::Image(image) = part
                && let (Some(base64), Some(media_type)) = (&image.base64, &image.media_type)
            {
                images.push(ToolResultImage {
                    base64: base64.clone(),
                    media_type: media_type.clone(),
                });
            }
        }
        let text_parts = parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text(text) => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        if let [text] = text_parts.as_slice() {
            return parse_structured_tool_result_text(&text.text);
        }
        if text_parts.is_empty() {
            JsonValue::Null
        } else {
            serde_json::to_value(text_parts).unwrap_or_default()
        }
    });
    let mut message = if images.is_empty() {
        Message::tool_result(&data.tool_call_id, result, data.error.clone())
    } else {
        Message::tool_result_with_images(&data.tool_call_id, result, images)
    };
    message.id = MessageId::from_uuid(event.id.uuid());
    message.created_at = event.ts;
    let mut metadata = HashMap::from([("tool_name".to_string(), json!(data.tool_name))]);
    if let Some(fingerprint) = &data.tool_call_fingerprint {
        metadata.insert("tool_call_fingerprint".to_string(), json!(fingerprint));
    }
    if let Some(fingerprint) = &data.tool_result_fingerprint {
        metadata.insert("tool_result_fingerprint".to_string(), json!(fingerprint));
    }
    message.metadata = Some(metadata);
    message
}

fn parse_structured_tool_result_text(text: &str) -> JsonValue {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        return JsonValue::String(text.to_string());
    }
    match serde_json::from_str(text) {
        Ok(value @ (JsonValue::Object(_) | JsonValue::Array(_))) => value,
        _ => JsonValue::String(text.to_string()),
    }
}

fn event_error(error: impl fmt::Display) -> AgentLoopError {
    AgentLoopError::event(error.to_string())
}

fn event_log_corruption(error: impl fmt::Display) -> EventLogError {
    EventLogError::Corruption {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use everruns_contracts::reasoning::{ReasoningContentPart, ReasoningText};
    use everruns_core::events::{EventContext, InputMessageData, OutputMessageCompletedData};

    use super::*;

    #[tokio::test]
    async fn concurrent_event_appends_receive_distinct_sequences() {
        let session_id = SessionId::new();
        let process = Process::builder("svit://local/concurrent-events")
            .unwrap()
            .build()
            .unwrap();
        let process = ProcessState::volatile(process);
        initialize_thread_state(&process, session_id, None, "system")
            .await
            .unwrap();
        let event_log = ProcessEventLog::new(process.clone());
        let first = EventRequest::new(
            session_id,
            EventContext::empty(),
            InputMessageData::new(Message::user("first")),
        );
        let second = EventRequest::new(
            session_id,
            EventContext::empty(),
            InputMessageData::new(Message::user("second")),
        );

        let (first, second) = tokio::join!(event_log.append(first), event_log.append(second));

        first.unwrap();
        second.unwrap();
        let page = event_log
            .read_page(EventReadRequest::new(
                session_id,
                everruns_core::host::EventReadLimit::default(),
            ))
            .await
            .unwrap();
        assert_eq!(
            page.events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![Some(1), Some(2)]
        );
    }

    #[tokio::test]
    #[cfg(feature = "persistence-turso")]
    // THREAT[TM-MSG-002] THREAT[TM-PERS-002]
    async fn only_an_answered_durable_turn_consumes_its_input_with_the_terminal_event() {
        let address = "svit://local/turn-input";
        let store = crate::TursoProcessStore::memory().await.unwrap();
        let durable = store
            .create(Process::builder(address).unwrap().build().unwrap())
            .await
            .unwrap();
        let session_id = SessionId::new();
        let process = ProcessState::persisted(durable).unwrap();
        initialize_thread_state(&process, session_id, None, "system")
            .await
            .unwrap();
        let input = crate::value!({"text": "question"});
        process.enqueue_inbox(input.clone()).await.unwrap();
        let event_log = ProcessEventLog::new(process.clone());
        let turn_completed = |reason| {
            EventRequest::new(
                session_id,
                EventContext::empty(),
                everruns_core::events::TurnCompletedData {
                    termination_reason: Some(reason),
                    final_message_id: Some(MessageId::new()),
                    ..Default::default()
                },
            )
        };
        let queued =
            |process: &ProcessState| process.view().lock().unwrap().read("/inbox").unwrap();

        // An iteration-capped turn reports completion, but Svit treats it as
        // a failure, so its input stays queued.
        process.begin_turn_input(&input).unwrap();
        event_log
            .append(turn_completed(TurnStopReason::MaxTurnRequests))
            .await
            .unwrap();
        assert!(!process.finish_turn_input().unwrap());
        assert_eq!(queued(&process), Some(Value::Array(vec![input.clone()])));

        process.begin_turn_input(&input).unwrap();
        event_log
            .append(turn_completed(TurnStopReason::EndTurn))
            .await
            .unwrap();
        assert!(process.finish_turn_input().unwrap());
        assert_eq!(queued(&process), Some(crate::value!([])));

        drop((event_log, process));
        let resumed = store.resume(address).await.unwrap();
        assert_eq!(resumed.read("/inbox").unwrap(), Some(crate::value!([])));
    }

    #[tokio::test]
    async fn oversized_event_payloads_fail_closed_at_the_event_log() {
        // THREAT[TM-DOS-003]: An event payload beyond the process limits never
        // reaches the durable event stream, and a bounded one still appends.
        let session_id = SessionId::new();
        let process = Process::builder("svit://local/bounded-events")
            .unwrap()
            .limits(Limits {
                max_text_bytes: 4 * 1024,
                ..Limits::default()
            })
            .build()
            .unwrap();
        let process = ProcessState::volatile(process);
        initialize_thread_state(&process, session_id, None, "system")
            .await
            .unwrap();
        let event_log = ProcessEventLog::new(process.clone());

        let error = event_log
            .append(EventRequest::new(
                session_id,
                EventContext::empty(),
                InputMessageData::new(Message::user("x".repeat(8 * 1024))),
            ))
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("maximum text bytes exceeded"),
            "{error}"
        );
        event_log
            .append(EventRequest::new(
                session_id,
                EventContext::empty(),
                InputMessageData::new(Message::user("bounded")),
            ))
            .await
            .unwrap();
        let page = event_log
            .read_page(EventReadRequest::new(
                session_id,
                everruns_core::host::EventReadLimit::default(),
            ))
            .await
            .unwrap();
        assert_eq!(page.events.len(), 1);
    }

    #[tokio::test]
    async fn thread_history_does_not_grow_the_process_snapshot() {
        let session_id = SessionId::new();
        let process = Process::builder("svit://local/growing-thread")
            .unwrap()
            .limits(Limits {
                max_value_entries: 80,
                ..Limits::default()
            })
            .build()
            .unwrap();
        let process = ProcessState::volatile(process);
        initialize_thread_state(&process, session_id, None, "system")
            .await
            .unwrap();
        let event_log = ProcessEventLog::new(process.clone());
        let snapshot_bytes = process.view().lock().unwrap().snapshot().unwrap().len();

        for index in 0..12 {
            event_log
                .append(EventRequest::new(
                    session_id,
                    EventContext::empty(),
                    InputMessageData::new(Message::user(format!("message {index}"))),
                ))
                .await
                .unwrap();
        }

        let view = process.view();
        let process = view.lock().unwrap();
        let thread = process.read("/thread").unwrap().unwrap().to_json();
        assert!(thread.get("events").is_none());
        assert!(thread.get("messages").is_none());
        assert_eq!(process.snapshot().unwrap().len(), snapshot_bytes);
    }

    #[tokio::test]
    async fn reasoning_artifacts_survive_the_canonical_event_projection() {
        // Providers require every reasoning artifact replayed verbatim, in the
        // position it was issued. The canonical event stream is the only place
        // that state is durable, so validation must accept it and the
        // projection must return it unchanged rather than dropping the part.
        let session_id = SessionId::new();
        let process = Process::builder("svit://local/reasoning-artifacts")
            .unwrap()
            .build()
            .unwrap();
        let process = ProcessState::volatile(process);
        initialize_thread_state(&process, session_id, None, "system")
            .await
            .unwrap();
        let event_log = ProcessEventLog::new(process.clone());
        let reasoning = ReasoningContentPart::opaque("anthropic")
            .with_signature("provider-signature")
            .with_encrypted("provider-payload")
            .with_text(ReasoningText::Plain {
                text: "Read /memory before writing.".into(),
            })
            .with_tokens(42);
        let mut message = Message::assistant("Committed the note.");
        message
            .content
            .insert(0, ContentPart::reasoning(reasoning.clone()));

        event_log
            .append(EventRequest::new(
                session_id,
                EventContext::empty(),
                OutputMessageCompletedData::new(message),
            ))
            .await
            .unwrap();

        let page = event_log
            .read_page(EventReadRequest::new(
                session_id,
                everruns_core::host::EventReadLimit::default(),
            ))
            .await
            .unwrap();
        let projected = messages_from_events(&page.events);
        let [projected] = projected.as_slice() else {
            panic!("expected exactly one projected message");
        };
        assert_eq!(
            projected.reasoning_parts().collect::<Vec<_>>(),
            vec![&reasoning],
            "replay state must round trip through the canonical event stream"
        );
        assert_eq!(projected.text(), Some("Committed the note."));

        // THREAT[TM-AUD-001]: canonical history stays host-owned. Reasoning
        // artifacts must not reach the guest-visible `/thread` projection.
        let view = process.view();
        let thread = view
            .lock()
            .unwrap()
            .read("/thread")
            .unwrap()
            .unwrap()
            .to_json();
        assert!(thread.get("messages").is_none());
        assert!(!thread.to_string().contains("provider-signature"));
        assert!(!thread.to_string().contains("provider-payload"));
    }

    #[tokio::test]
    async fn paged_event_log_observes_later_appends() {
        let session_id = SessionId::new();
        let process = Process::builder("svit://local/seeded-event-cache")
            .unwrap()
            .build()
            .unwrap();
        let process = ProcessState::volatile(process);
        initialize_thread_state(&process, session_id, None, "system")
            .await
            .unwrap();
        let initial_log = ProcessEventLog::new(process.clone());
        initial_log
            .append(EventRequest::new(
                session_id,
                EventContext::empty(),
                InputMessageData::new(Message::user("first")),
            ))
            .await
            .unwrap();
        let state = {
            let view = process.view();
            let process = view.lock().unwrap();
            load_thread_state(&process).unwrap().unwrap()
        };
        let event_log = ProcessEventLog::seeded(process, Some(&state)).unwrap();
        let request =
            EventReadRequest::new(session_id, everruns_core::host::EventReadLimit::default());
        assert_eq!(
            event_log
                .read_page(request.clone())
                .await
                .unwrap()
                .events
                .len(),
            1
        );

        event_log
            .append(EventRequest::new(
                session_id,
                EventContext::empty(),
                InputMessageData::new(Message::user("second")),
            ))
            .await
            .unwrap();

        assert_eq!(event_log.read_page(request).await.unwrap().events.len(), 2);
    }
}
