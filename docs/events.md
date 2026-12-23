# Events

## The journal

Every commit and every canonical reason/act event of a process has one
position in its journal. Read it with a cursor:

```rust
let mut journal = svit.journal();
while let Some(entry) = journal.next().await? {
    if let Some(change) = entry.change() {
        println!("{} commit v{} {:?}", entry.position, change.version(), change.paths());
    }
    if let Some(message) = entry.message() {
        println!("{} {:?} {:?}", entry.position, message.role, message.text());
    }
    if entry.completes_turn() {
        println!("{} turn completed", entry.position);
    }
}
```

`next` waits while the loop is open, returns `None` after the loop stopped and
every entry was read, and returns `SvitError::LoopFailed` after a failed loop.
A cursor never lags: it reads the journal itself, so a late or restarted
client resumes with `journal_after(position)`. `journal_tail()` starts at the
current end. A persisted process reads its durable journal; a volatile one
keeps the newest 16,384 entries in memory. Conversation messages and turn
boundaries are projections of entries, not separate streams.

`journal.next_reply()` skips to the final agent message of the next answered
turn, which is how a host waits for a reply. `journal.ready()` returns the
entries already recorded without waiting, for hosts that poll on a frame tick.

## Turn order

```mermaid
sequenceDiagram
    participant H as Host
    participant I as Inbox
    participant L as Reasoning loop
    participant J as Journal
    H->>I: send message
    I->>J: commit /inbox append
    L->>J: canonical events (input, model, tools)
    L->>J: commit tool writes
    L->>J: turn.completed and inbox acknowledgement
    J-->>H: cursor reads entries in position order
```

A persisted Svit writes the turn's `turn.completed` event and the inbox
acknowledgement in one commit, so after a crash an answered message is never
processed again. If the turn fails, the inbox item remains committed for
recovery and the cursor returns a bounded sanitized `LoopFailed` diagnostic.

`Svit::recent_events(limit)` and `Svit::recent_messages(limit)` read a bounded
newest window of the conversation, for hosts that render history before
following the journal tail.

## Consuming commit notifications

A commit `Change` is an invalidation signal, not a state payload. Its paths identify
what may be stale. The host reads an owned value back through `Svit::read` or
uses `Svit::read_versioned` when the value and process version must come from
one observation.

Content hashes let a cache retain an unchanged subtree even when an ancestor or
descendant path was touched. A removed path has no resulting hash. Mounted
content has no committed content hash because the source lives outside the
process.

Only writes performed through this process produce mount-path notifications.
An external edit to a mounted folder or database does not produce a journal entry, so
a host caching mounted data must refresh it according to its own policy.

## History and snapshots

Canonical reasoning events are host infrastructure partitioned by process and
session. With the local persistent adapter they live in a paged `EventLog`; a
volatile Svit keeps them in memory for its lifetime. `/thread` contains bounded
session metadata, not the event history.

Process snapshots therefore do not grow with the conversation and do not carry
canonical event history. A process-only fork begins a fresh session. A durable
store fork can share the exact immutable event prefix and then append an
independent child history.

Process transactions and canonical reasoning events share one durable journal
per process: every committed entry of either kind takes the next journal
position, so persisted history has one total order and one fork boundary.
Process version still orders committed roots, and each session's event
sequence still orders canonical reasoning records for the loop.

## Cursor behavior

Create a cursor before starting the loop, or open one at a known position,
when the initial sequence matters. Each cursor is independent and reads the
journal itself, so a slow cursor never drops entries.

The executable inbox and completed-turn behavior is covered by
[`process_reasoning.rs`](../crates/svit/examples/process_reasoning.rs).
