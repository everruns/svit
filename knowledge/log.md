# Svit Knowledge Update Log

## 2026-12-23

* **Everruns upgrade**: The Everruns `main` lock moves from `1ad53124`
  (0.53.1) to `10d1b8c9` (0.55.0) in the workspace and the personal-agent eval
  lock. `Capability::system_prompt_contribution` now receives the capability
  config, so `ProcessCapability` takes and ignores it. The upgrade brings the
  registry versions the Everruns lock requires (jsonschema 0.66, serde-saphyr
  3.1, fancy-regex 0.21, regex 1.13.2). `granit-parser` stays at 3.1.0, the
  version Everruns locks, because 3.1.1 is within the seven-day release hold.
* **Run and simulate**: Recorded the decision in [Running and Simulating Svit](research/run-and-simulate.md): one journal cursor, recorded observations for replay and simulation, a Process/Driver/World split, and agent-first surfaces instead of a TUI-first host.
* **Journal cursor**: `Svit::journal` reads the single journal by position (durable: the adapter's journal table; volatile: the newest 16,384 entries in memory) and wakes on a generation counter rather than carrying values on a channel. The first `svit-cli` test reproduced the old API's race (a reply arrived before the events that preceded it); the CLI now follows only the cursor. `SvitEvent` and `Outbox` remain until Lampa, the eval, and tests migrate.
* **Serve and hot reload**: `svit serve` holds one instance running and serves MCP (initialize, tools/list, tools/call; tools send, read, ls, write, exec, log) on stdio. Watched files are polled every 250 ms and applied only between requests: a changed `.lisp` file is committed to `/lib/<name>`, and a changed instructions file restarts the persisted process, because Everruns fixes the system prompt when the agent is built. The integration test holds both edits to the 2 s budget.
* **Inspector**: `svit serve --inspect <port>` serves a read-only page and JSON endpoints from the serve loop itself: HTTP requests become queries answered between MCP requests by the same `read`, `ls`, and `log` code, so the page can never see a half-applied reload. Loopback bind, a loopback `Host` check against DNS rebinding, and `GET` only (TM-INF-003). Checking it in a real browser found that the `svit` binary deadlocked on its first MCP reply: `main` held the std stdout lock for the whole run while `serve` wrote through Tokio's stdout; the in-process test used pipes and missed it, so a test now drives the built binary.
* **Secret handles**: Agent-written integrations are `/lib` scripts over the `http` port, so P5 started with credentials rather than a new port type. `HttpSecrets` binds a value to a name and a URL scope; scripts write `{"secret": name, "prefix": text}` as a header value. The scope check is separate from the HTTP policy, so even unrestricted HTTP keeps a secret on its own service, and responses are redacted before the script sees them (TM-CAP-009). The binding is by name rather than a typed handle value because the name alone grants nothing beyond what the host already bound.
* **MCP servers as ports**: `svit --mcp <name>=<command>` lives in the CLI host, not the svit crate, because spawning a process is host authority the trusted core does not hold. Each tool listed at start becomes a `<name>.<tool>` port; the server gets a cleared environment so provider keys are not passed to third-party code by default (TM-CAP-010). The test attaches a second `svit serve` as the server, so svit can drive another svit as a port.
* **Grant approval**: An approval is a host file (`grants.json` beside the instance database) written by `svit grant`, not process state, because anything in the process can be written by a script or restored from a snapshot (TM-CAP-011). The agent asks in its reply, the person runs `svit grant`, and a running `serve` restarts with it on the next reload tick. Approved HTTP is an allowlist that includes each secret's scope; `--grant http` stays the unrestricted research grant.
* **GitHub flow, live**: On gpt-6.1-terra with a real token approved through `svit grant secret`, a fresh instance asked to add authenticated GitHub support wrote `/lib/github` with the `{"secret": "github", "prefix": "Bearer "}` header, called `GET /user`, and named the account; the token appeared in none of the CLI output, the snapshot, or the instance files. Asked only for public data, the model wrote an unauthenticated script and ignored the secret, which is fine. Both runs first tried `string-append`, which Svit Lisp lacks (`concat` exists), and recovered from the error.
* **Drivers**: The driver seam lives in `svit-sim`, where a scenario fixes the process, world, user, and checks, rather than inside `Svit`, whose 2.5k-line loop integration would have to be split first. `LispLoop` runs the loop as `/lib/agent-loop` over the `llm` port; port calls are replayed deterministically inside one activation, so a loop turn is bounded by the port-call limit (L-055). Live on gpt-6.1-terra, a refund scenario scored 1.0 under both drivers with the same three world calls. llmsim cannot script the Lisp loop: each `llm` port call is a fresh one-prompt conversation and its scripted and sequence modes restart per conversation, so tests serve the loop's `llm` port with a scripted `Port` (`LispLoop::model_port`).
* **Lampa on the journal**: Михайло chose to keep Lampa and rebuild it on the journal rather than retire it. `App::apply(entry)` is now the only way state enters the console; startup folds the newest 4,096 entries instead of calling `recent_events` and `recent_messages`, and the optimistic user echo with its reconciliation and message-ID dedupe is gone, since the journal delivers each entry once in order. In a volatile process the turn's inbox acknowledgement commits just after the answer, so the console's version catches up one tick after the reply. Checked in a pty on gpt-6.1-terra: a second session with no input showed the first session's conversation.
* **Personal-agent eval subject**: The Meta Model API no longer serves `muse-spark-1.3-contributor`; the default target is now `meta/muse-spark-1.3`, and "model not available" counts as infra rather than an agent failure. One run each on the hardened set: 0.894 on the eval's previous loop, 0.924 through `svit_sim::run`, with per-task swings in both directions.
* **Simulations**: New `svit-sim` crate owns the conversation loop (`run`), the `World` and `User` traits, a generic `JsonWorld` (top-level arrays and objects become CRUD ports), `ModelUser` (a simulated user over a Svit `Reasoner`, so `Recorder`/`Replay` cover it too), `ScriptedUser`, and the check language moved from the personal-agent eval. `Reasoner::complete` is the public one-shot completion the user model runs on. `svit sim <scenario.json>` runs and grades a scenario file. The eval keeps its own service world, OpenAI user simulator, and judge, and plugs them into `svit_sim::run`.
* **Record and replay**: `svit::Recorder` wraps a live reasoner and HTTP transport and keeps each response; `svit::Replay` answers from the recording with no network. Model requests match by a digest of the non-system conversation (role, text, tool calls, tool call id), HTTP requests by method, URL, and body digest, each as the earliest unused match, so concurrent calls replay. An unmatched request fails the run as divergence (TM-AUD-003); request headers and credentials are never stored (TM-INF-002). `examples/recordings/recorded_session.json` is a real gpt-6.1-terra session that CI replays; `SVIT_RECORD=1` rewrites it. Observations live in a file beside the journal for now (L-054).
* **Broadcast channels removed**: `SvitEvent`, `Events`, `Outbox`, and `ObserveError` are gone; Lampa, spawn, the personal-agent eval, examples, and tests read the journal (`next_reply` for a turn's answer, `ready` for frame-tick polling). A volatile `next_reply` returns at `turn.completed`, just before that turn's inbox acknowledgement commit.
* **CLI**: Added `svit-cli` (binary `svit`), a headless JSON-lines client over the public API for sending turns and reading, writing, and executing process state. Lampa receives no new features.
* **Dependency audit**: serde_json 1.0.157 and url 2.5.9 (with
  form_urlencoded 1.2.3) fix RUSTSEC-2026-0649, -0650, -0659 (untrusted JSON
  stack overflow, RawValue validation, non-UTF-8 errors) and RUSTSEC-2026-0592
  (nested `blob:` URL stack overflow). These advisories were published after
  the previous push to `main`. Both releases are older than seven days and
  match the Everruns lock. No advisory exception was added.

## 2026-11-20

* **Dependency refresh**: Rust 1.99.0 to 1.100.0, Turso 0.8.1 to 0.8.3, Tuika
  0.12.0 to 0.13.0 with `tuika-codeformatters` 0.7.0, and the Everruns `main`
  lock to `1ad53124` (0.53.1). Registry releases published within the last
  seven days were held back, as before: Turso 0.8.4 and
  `tuika-codeformatters` 0.8.0 wait for the next refresh. `llmsim` 0.9.0 is
  the exception because the Everruns lock requires it. The eval lock moves to
  rustls 0.23.46. The site keeps Nimbus 0.9: 0.20 requires a reviewed
  migration of the agent Markdown and llms routes, which is separate work.
  The site stays on TypeScript 6 because `@astrojs/check` does not support 7.
* **Advisory exceptions**: cargo-deny 0.21 fails on RUSTSEC-2026-0543 and
  RUSTSEC-2026-0555 (chrono and chrono-tz unmaintained, no safe upgrade).
  Both crates enter only through Everruns and Turso, so `deny.toml` ignores
  exactly those two IDs; [L-053](operations/limitations.md) tracks removal.

## 2026-10-28

* **Dependency audit**: Patch updates to pulldown-cmark 0.13.5, rustls 0.23.46,
  rustls-webpki 0.103.16 and webpki-root-certs 1.0.10 remove the seven
  vulnerability findings in the locked graph. Tokio 1.53.3 addresses the
  additional AsyncFd unsoundness advisory. The TLS verification fixes affect
  network clients; Lampa's Markdown parser does not enable the vulnerable
  wikilink option, and rustls Brotli certificate decompression is not enabled.
  Updating Everruns removes its unmaintained serde_yaml/unsafe-libyaml parser
  dependencies from Svit's graph. No advisory exception was added. Ketos's
  legacy dependency limitations remain [L-025](operations/limitations.md).

* **Framework YAML parsing**: Everruns contracts/core use maintained
  serde-saphyr with YAML 1.2 scalar behavior, literal merge keys, bounded parsing
  and source snippets disabled in errors. File includes and interpolation stay
  disabled. Compatibility evidence covers skill descriptions, aliases and
  agent-package format round trips; negative tests reject excessive nesting.
  Svit's consumer checks cover 257 tests, feature/workspace Clippy, documentation,
  11 deterministic examples and repository validators. `cargo deny` passes
  without new exceptions, and the graph contains neither serde_yaml nor
  unsafe-libyaml.

## 2026-10-25

* **Personal agent eval**: `evals/personal-agent/` is a graded Mira study of
  30 hard personal-assistant tasks against a live Svit process, with a
  simulated world, a simulated user, and scripted replies from other people.
  Muse Spark 1.3 Contributor scores 0.892 on the hardened set (0.938 before
  hardening). See [Personal Agent Eval](operations/personal-agent-eval.md).

* **Turn outcome and inbox acknowledgement commit together**: A durable
  reasoning loop now writes `turn.completed` and the `inbox.acknowledge`
  transaction for that turn's input in one Turso transaction, closing the
  crash window in which an answered input stayed queued and ran again on
  resume. The pair is taken only for an answered outcome, read from the
  Everruns `termination_reason` that `turn.completed` carries since the
  dependency moved to Everruns `92c954d0`; an iteration-capped turn keeps
  its input. Other reasoning steps still commit separately.

## 2026-10-19

* **Shared journal**: Canonical Everruns events and process transactions now
  share one address-local journal in the Turso adapter: one position, one
  hash chain, and one CAS head that both writers advance under a shared lock.
  Resume validates event entries in the chain and reduces only transactions,
  so process snapshots still exclude conversation history. Recovery
  checkpoints trigger by distance because events leave gaps between
  transaction positions. Schema 4 migrates earlier stores by copying their
  transaction chain into the journal; their events stay pre-journal history.
  A reasoning step and its process change are not yet one database commit.
* **Range thread history reads**: Paged, recent-event, and recent-message
  reads now issue one sequence-range query per stored fork segment instead of
  one lookup per event. Contiguity is still checked, so a missing row inside
  the retained range remains corruption. On 70,000 events the full read fell
  from 4.4 s to 1.6 s and the 200-event window from 11 ms to 3.8 ms.

## 2026-10-12

* **Shared event log evaluation**: Added the `event_log` benchmark and
  recorded its results in `research/shared-event-log.md`. One typed,
  kind-indexed physical log matches the split layout on resume and reads;
  embedding events in the process root grows turn cost linearly; one commit
  per turn is 4.6 times faster than one per record.
* **Thread event lookup by sequence**: Turso planned the exact-sequence
  thread event read through the `(address, event_id)` unique index, so each
  read scanned every event of the address and Everruns' per-turn history load
  cost O(history²). On 70,000 events the full paged read took 868 seconds and
  a 200-event recent window 5.2 seconds. The lookup now orders by sequence,
  which selects the `(address, session_id, sequence)` key: 4.4 seconds and
  11 milliseconds. A query-plan unit test guards the index choice. Paging still
  issues one query per event; a range read remains under implementation.

## 2026-10-11

* **Everruns refresh**: Updated the pinned Everruns workspace from `74841cbb`
  to `08820131` (0.47.0). Everruns retired `everruns-host`,
  `everruns-builtins`, and `everruns-provider`; their APIs now live in
  `everruns-core` behind the `host` and `builtins` features and in
  `everruns-contracts`. `Message` became `RuntimeMessage`; Svit keeps
  `svit::Message` as its re-export name.
* **Conditional event append**: Everruns made `EventLog::append_conditional`
  a required single-writer primitive. Both Svit thread logs check the
  session's highest assigned sequence inside the same lock (volatile) or write
  transaction (Turso) that assigns the next one, and fail with
  `SequenceConflict` without writing. The highest assigned sequence includes a
  reclaimed retention prefix, consistent with TM-AUD-002's rule that appended
  sequences never reuse a reclaimed one. `ProcessEventLog` applies the same
  session and payload admission (TM-DOS-003) to both append paths.
* **Provider-opaque content**: `ContentPart` gained `ProviderOpaque`, assistant
  content retained only for provider replay. Like reasoning replay state it is
  stored whole in the canonical event stream and never rendered by Lampa; no
  builtin exposes thread messages, so no guest-visible surface changes.
* **Dependency refresh**: Turso 0.8.0-pre.3 to 0.8.1 (first non-pre-release
  pin; `L-029` now describes an exact 0.x pin rather than a pre-release),
  Tuika 0.11.1 to 0.12.0 and `tuika-codeformatters` 0.5.0 to 0.6.0 (Tuika owns
  its cell grid, so Lampa drops its direct ratatui dependency), syn 2 to 3, and
  Rust 1.95.0 to 1.99.0. Registry updates published within the last seven days
  were held back; `llmsim` 0.6.0 is the exception because the Everruns lock
  requires it.

## 2026-09-15

* **Everruns refresh**: Updated the pinned Everruns workspace from `66c20400`
  to `74841cbb` (`everruns` 0.18.2 to 0.21.0, `everruns-host` 0.20.1 to 0.21.0,
  `everruns-provider` 0.22.0). `ContentPart` gained two variants, `File` and
  `Reasoning`, so Svit's message boundary now carries file references and
  provider reasoning artifacts without host translation.
* **Reasoning artifacts**: A reasoning part carries readable text alongside
  opaque provider replay state (`signature`, `encrypted`, `item_id`). Providers
  verify that state against the exact position it was issued in, so the
  canonical event stream stores the part whole and the projection returns it
  unchanged. Validation is unchanged: the part is ordinary guest-shaped JSON
  measured against the same process limits as any other event payload.
* **Replay state stays host-owned**: Reasoning never reaches the guest. No
  builtin exposes thread messages, and `/thread` remains bounded metadata
  (TM-AUD-001), so the bump adds no guest-visible surface and needs no new
  threat ID. Lampa renders only `display_text`; `signature` and `encrypted` are
  replay state rather than content and are never drawn. Opaque-only reasoning
  does not pull a tool-only message out of the compact tool row.
* **Dependency posture**: Everruns is a sibling project, so its types are
  re-exported directly (`ReasoningContentPart`, `ReasoningText`) rather than
  wrapped. No new license or advisory exception was required.

## 2026-08-22

* **Tuika dependency refresh**: Updated Lampa from Tuika 0.10.0 to 0.11.0 and
  `tuika-codeformatters` from 0.4.3 to 0.5.0. The formatter's new per-language
  features remain enabled by default, preserving Lampa's existing highlighting
  surface without configuration changes.

## 2026-08-21

* **Visual identity**: Adopted a radiant sunrise above two sweeping horizons
  as Svit's mark, connecting the Ukrainian name `svit` (world) with a world
  becoming visible. The canonical color and monochrome SVG sources live at the
  repository root; transparent 1024 px PNGs are derived from the same geometry.
* **Public site**: Replaced the early marketing page with a factual project
  index and Nimbus-rendered canonical documents. The site follows Tuika's
  Astro 7, Tailwind 4, pnpm, Nimbus Docs, and Cloudflare static-assets stack;
  its build synchronizes a dedicated public overview, `SECURITY.md`,
  `CHANGELOG.md`, and public `docs/` sources into generated content. README
  remains repository documentation rather than the site overview.
* **Bounded canonical history**: Canonical reasoning events were append-only
  with no retention boundary, so a long-lived Svit grew without bound on disk
  and a volatile one grew in host memory for its whole lifetime; `cut` bounded
  only the process transaction log. `ThreadHistoryRetention` adds an explicit
  host cut that reclaims every event at or below a boundary and records that
  boundary durably. It fails closed unless a compaction checkpoint already
  replaced the prefix, the boundary is inside the committed range, and no fork
  inherits it (TM-AUD-002). The recorded boundary is a floor rather than a
  deletion marker: reads start after it, a cursor below it expires, and
  appended events never reuse a reclaimed sequence. Volatile Svit instances now
  own their compaction checkpoints so they enforce the identical contract.
  Retention stays manual host policy (`L-050`) and blob reclamation remains
  cut-local (`L-052`).
* **Reclaimed cut envelopes**: A process transaction `cut` deleted its covered
  rows but left their content-addressed envelopes in `blobs`, so repeated cuts
  accumulated unreachable bytes forever. The cut now collects those hashes
  before deleting the rows and, once every row is gone, removes each hash no
  base, transaction, thread event, checkpoint, or snapshot still references.
  Content addressing makes the reference check mandatory rather than optional:
  an identical envelope can remain reachable from another address. Reclamation
  stays proportional to what the cut removed, and no collector runs on a
  schedule (`L-052`, TM-DOS-009).
* **Bounded committed tree**: `Limits` capped depth, entries, and bytes per
  value but never the state those writes accumulate into, so a script
  committing one small node per activation grew the committed root and every
  snapshot of it without end. `max_tree_nodes` and `max_tree_text_bytes` are
  now measured over the whole root inside `validate_root`, the single boundary
  that already guards commit, restore, fork, and recovery, so an over-large
  root cannot be committed, restored, or forked back in (TM-DOS-012). Both
  limits are published under `/system/limits`, which moves snapshots to format
  10. This retires `L-051`; its ID is not reused.
* **Site delivery**: Connected the `svit-site` Worker to `everruns/svit` through
  Cloudflare Workers Builds. Production builds follow `main`, run from `/site`
  with pnpm, retain the unrestricted watch path required by synchronized root
  documentation, and deploy automatically to `svit.everruns.com`; preview
  builds are disabled. The Cloudflare GitHub App explicitly includes the Svit
  repository so GitHub push events reach the production trigger.
* **Documentation diagrams**: Mermaid fences render as responsive diagrams in
  the Nimbus site, lazy-loading the client renderer only on diagram pages and
  following the active light or dark theme. Strict rendering remains enabled,
  and the source code block is the no-JavaScript and parse-error fallback.
* **Documentation code highlighting**: Shiki emits dual-theme token colors
  inline for fenced code. This keeps syntax highlighting independent of the
  Nimbus static-build class registry, and the site verifier rejects Rust blocks
  without complete light and dark token styles.
* **Public runtime concepts**: Added dedicated public references for `/memory`,
  explicit host-attached ports, and the distinct process-change, canonical
  reasoning, message, outbox, and failure event surfaces.

## 2026-08-20

* **Everruns dependency refresh**: Advanced the locked Everruns `main`
  revision from `18296be8` to `66c20400`. The resolved facade and test support
  are 0.18.2 and `everruns-host` is 0.20.1; the Svit integration compiled
  without an API adaptation.
* **Tuika dependency refresh**: Updated Lampa from Tuika 0.9.0 to 0.10.0 and
  `tuika-codeformatters` from 0.4.2 to 0.4.3. Lampa compiled without an API
  adaptation; Tuika's alternate-screen mouse capture remains opt-in.
* **Explicit port grants**: Removed the authority-bearing standard port bundle
  and build-time reasoner/HTTP derivation. Hosts now register `http`, `llm`, and
  `spawn` individually. Allowlisted HTTP remains the default explicit form;
  `http_unrestricted` names the broader research-host grant at the call site.
  Lampa deliberately registers unrestricted HTTP and uses its selected
  reasoner for both nested model calls and child turns (TM-CAP-004).

## 2026-08-18

* **Bounded event payloads**: Restored the process limit on canonical event
  payloads. Externalizing thread history moved model and tool output out of
  validated process memory and into the paged EventLog, where no Svit
  validation ran, so an activation could commit output beyond
  `max_text_bytes` and its terminal failure never reached subscribers.
  `ProcessEventLog` now validates the guest-visible payload of message and
  tool-completion events against the committed limits and fails the append
  closed (TM-DOS-003).
* **Content-hash tree**: Every committed node now publishes a structural
  SHA-256 content hash covering its own subtree and nothing above it, so an
  unchanged subtree keeps its hash across commits, forks, and snapshots. The
  root hash is that tree's root rather than a digest of the whole serialized
  root, `Process::node_hash` reads one node's hash, and a `Change` publishes
  the hash each reported path and its ancestors now have, with `None` for a
  removed path. Clients revalidate caches by content instead of discarding
  everything a change could have touched. Snapshot format 8 to 9; mount paths
  publish no hash because their content is external.
* **Host overlays are not commits**: Lampa's bounded thread projection is a
  host overlay, so appending to it refreshes only the overlay rows instead of
  reporting a process commit at the current version.
* **Non-blanking console cache**: A change notification reaches the root,
  because a write below a node changes that node's value and can change its
  child listing. Lampa discarded every touched entry, so any commit, including
  its own host-side thread-history append, left the console with nothing to
  paint until the next resolution. Resolved nodes, listings, and values now
  stay on screen marked stale and are replaced as each one is read again; a
  refreshed listing drops the rows the process no longer reports.
* **Everruns 0.18 kernel boundary**: Moved the pinned Everruns `main` commit to
  the 0.18 neutral-kernel layout. `everruns` no longer re-exports
  `everruns-core`, and the provider-facing surface Svit consumes at the host
  boundary (`typed_id`, `error`/`AgentLoopError`, `DriverRegistry`,
  `ModelSpec`, `Provider`, `ToolResultImage`) now lives in `everruns-provider`.
  Svit depends on `everruns-core` and `everruns-provider` directly instead of
  routing those imports through the facade.
* **Engine-owned sessions**: The one-shot native `llm` port now runs its turn
  through `everruns::Engine::create`, because engines own the session lifecycle
  and `Agent::session` is gone.
* **Capability configuration**: The process and compaction capability
  configuration uses `everruns::CapabilityRef`, the public name of the type
  core previously re-exported as `AgentCapabilityConfig`.

## 2026-08-17

* **Runnable reasoning contract reconciliation**: Made the canonical knowledge
  consistent with the implemented separation between bounded `/thread`
  metadata and the paged EventLog. Process transactions describe process-root
  changes only; canonical events, message presentation, recent-history reads,
  and Everruns compaction checkpoints use the EventLog. Lampa's tree history
  remains a bounded host overlay, not Svit state, a snapshot, or model context.
* **Execution and trust boundaries**: Recorded that model-facing `exec` can run
  transient inline source through the ordinary activation boundary, including
  ports and durable writes, while named `/lib` scripts are reusable durable
  source. Svit intentionally has no model-specific operation or script
  allowlist, but every guest source, input, value, snapshot, and interpreter
  boundary remains untrusted. The standard research HTTP transport is
  redirect-denying and in-memory; large responses must be reduced before a
  persistent or model-visible value boundary, with streaming and file-backed
  transfer deferred.

## 2026-08-16

* **Bounded thread-history presentation**: Canonical events remain in Svit's
  paged EventLog rather than serialized `/thread` state. Svit now exposes
  bounded recent-event reads and canonical-event observations; Lampa projects
  the latest 200 events and 500 messages as read-only `/thread/events` and
  `/thread/messages` rows without changing process snapshots or model context.

## 2026-08-15

* **Reasoning scenario suite**: Added the first deterministic model-driven
  acceptance scenario: a model writes `/lib/summarize-model-catalog`, runs it
  through `exec`, fetches the generic `models.dev/models.json` fixture through
  `/ports/http`, uses Svit Lisp `jq` to reduce it, and persists only the count
  and newest GPT records at `/memory/model_catalog`. The fixture exceeds the
  persistent value envelope; HTTP and jq carry it only as activation-local
  in-memory data until the script reduces it. Inline `exec` is available for
  one-off scripts, including port calls and durable writes; named `/lib`
  scripts are reserved for reuse.
* **Svit Lisp data library**: `jq` and `search` are now standard-library
  functions, rather than `/ports` capabilities. Jq decodes JSON text and JSON
  HTTP response bodies before evaluation, returns emitted values as an array,
  and has an end-to-end HTTP-to-jq script test covering the filtered-tree
  workflow. Search walks the transactional process tree directly.
* **Trusted Svit execution**: Removed the model-specific read/exec capability
  mode and script allowlists. A Svit reasoning loop always receives the
  complete process surface; attached ports and mounts remain the explicit
  host-authority boundary.
* **Tuika tree host**: Upgraded Lampa to Tuika 0.9 and replaced its local
  expanded-row, selection, viewport, and tree hit-testing mechanics with
  `TreeState` and `TreeList`. The process remains the sole durable state owner;
  Lampa supplies only lazily resolved path rows and labels.

## 2026-08-14

* **Scripted port composition**: Removed `L-005`. Svit-hosted Lisp now
  resolves both `/lib` scripts and the exact `/ports` ports attached by its
  host. An async port suspends guest execution; Svit executes it once and
  replays pure guest segments with recorded results before committing guest
  state once. External effects remain immediate and non-transactional under
  `L-036`. A persisted model-authored HTTP script and a post-HTTP rollback case
  provide end-to-end evidence. Bare `Process::exec` remains `/lib`-only because
  serialized process state contains no host authority, and reversed Lisp
  arguments receive an actionable diagnostic.
* **Bounded durable resume**: Turso now atomically replaces one validated
  recovery checkpoint every 32 process transactions and after replaying an
  older uncheckpointed tail. Resume mutates only its unpublished
  reconstruction, validates complete state and root hashes at bounded
  boundaries, and replays only the newer tail. Recovery blobs now store the
  process snapshot directly, and the resumed reasoning loop reuses the already
  validated thread projection instead of decoding it repeatedly through the
  Everruns event reader. On a copied 839-event Lampa `test1` store, the
  development build restored the 10 MB process in roughly one second and
  constructed reasoning in roughly 0.35 seconds, down from more than 100
  seconds without deleting retained history.
* **Compact store snapshots**: Advanced store snapshots to
  `svit-store-snapshot@2`, embedding the process image as structured JSON
  instead of an integer array while retaining reads of format 1.
* **Lampa transcript selection**: Integrated Tuika's captured mouse selection
  and OSC 52 clipboard path. Plain transcript drags highlight and copy visible
  text, `Ctrl+C` re-copies an active range, and memory-tree clicks keep their
  existing selection behavior.
* **Live reasoning timeline**: Lampa now follows newly committed
  `/thread/messages` entries, rendering intermediate model commentary and tool
  calls while a turn runs. Outbox observation marks completion only, and
  message-ID deduplication reconciles optimistic inbox display with the durable
  projection.
* **Compact tool rows**: Lampa now replaces a pending tool call with one
  Yolop-style completion row containing status, operation, target, and a
  bounded result summary. It derives port names from `/ports` exec paths and
  no longer exposes opaque tool-call IDs.
* **Turn completion**: Removed Svit's hidden eight-iteration override so
  Everruns owns its default loop policy. An explicit cap reached before a final
  answer now fails the Svit turn, retains the inbox item, and never publishes a
  tool call as completed outbox output.
* **Thread history limits**: Separated append-only `/thread/events` and
  `/thread/messages` collection bounds from the per-value entry budget. Every
  record remains independently validated, while the encoded thread and record
  counts have hard envelopes; recorded missing compaction as `L-047`.
* **Canonical domain model**: Made `Svit` the runnable unit that owns one
  reason/act loop, durable conversation thread, and `Process`. The embedding
  application is the host, `Reasoner` binds model and provider, an activation
  is one script transaction, and a turn is one reason/act cycle. Removed the
  separate “Svit agent” entity from current documentation.
* **Current persistence boundary**: Reconciled architecture, process,
  limitations, proposal, and public skill guidance with the implemented
  `Svit::persisted` path. Local Turso persistence covers inbox, reasoning
  events, derived messages, port refresh, acknowledgements, memory,
  snapshots, and forks; durable control receipts, crash qualification, and
  distributed ownership remain open under `L-006`.
* **One operation vocabulary**: Restated the complete process contract as
  `discover`, `read`, `stat`, `write`, `remove`, and `exec` across host calls,
  model tools, and Svit Lisp.

## 2026-08-13

* **One persistence stream**: Named the sole address-keyed envelope
  `ProcessTransaction`; canonical Everruns events remain values appended under
  `/thread/events`, with `/thread/messages` committed as their checked
  projection rather than as a second log.
* **Adapter contract**: Made transaction construction, canonical encoding,
  decoding, integrity validation, and replay available independently of Turso
  through `ProcessTransaction`, `TransactionHead`, and `TransactionQuery`.
  Storage CAS, fencing, ambiguous-write recovery, forks, cuts, and snapshot
  evidence remain adapter obligations (`L-041`).
* **Durability claim boundary**: Documented the S3 conditional-head mapping and
  kept distributed Durable Object guarantees, durable control receipts, and
  formal/model-checked evidence explicitly under implementation.
* **Everruns host composition**: Advanced the pinned Everruns `main` revision
  and made Svit's embedding boundary explicit. Svit now supplies a narrow
  `HostComposition` containing its process capability and selected provider
  driver; `HostBackends` remains the separate process-backed event-store
  bundle. Everruns' still-current `InProcessRuntime` stays private behind the
  `Svit` contract. The updated graph no longer includes the unused fetch, Bash,
  and A2A dependency trees, so `L-039` and their stale audit and license
  exceptions are retired.
* **Compile-checked script embedding**: Added `svit_script!` for direct Lisp
  forms, source string literals, and package-relative files. It catches Lisp
  parser/compiler failures during the Rust build while leaving configured
  limits and execution semantics at the process boundary.
* **Script test harness**: Added `svit_script_test!`, which installs one subject
  in a fresh real process and requires the test body to exercise and assert the
  activation behavior.
* **Build-time compiler boundary**: Compile checking uses a fresh restricted
  Ketos interpreter with null I/O, a null module loader, and bounded resources;
  added `TM-ESC-004` and `TM-DOS-011` with focused evidence.
* **Complete commit observation**: Moved transient commit publication into the
  shared process-state transition boundary. Host operations, reasoning tools,
  inbox transitions, Lisp activations, thread events and metadata, and port
  catalog refresh now publish after the owned read projection is current.
* **Stable batched navigation**: Lampa retains the first selected path across
  all commit notifications drained before a frame. Temporary ancestor rows
  produced during invalidation can no longer replace operator selection or
  collapse the perceived navigation context.
* **Per-instance Lampa stores**: Each lowercase filesystem-safe instance ID now
  maps to `instances/{instance-id}/svit.db` below `LAMPA_DATA_DIR`; existing
  databases fail closed when their root address does not match.
* **Explicit process import**: `ProcessStore::import` records an `imported` base
  at the current version and root hash, then starts a new event tail. Lampa's
  `--import-legacy` uses it once for a selected address without pretending to
  preserve the source event or fork topology (`L-046`).

## 2026-08-12

* **Virtual mounts**: Replaced construction-time snapshot imports with virtual
  mounts. `/mounts/<name>` commits only a descriptor (kind, host-disclosed
  source, locality, and granted access) while nodes below it resolve through a
  host-attached `MountProvider` when they are read, discovered, stated, or
  written. Mount size is now independent of process and snapshot size.
* **Node facts and locality**: Added `stat(path)`, which answers with one facts
  vocabulary for the whole tree: kind, access, locality, mount, path, source,
  attachment, and provider facts such as byte size, modification time, and a
  folder mount's git branch and commit. `locality` states the cost class
  (`cache`, `local`, or `remote`), so a caller can weigh a read before making
  it. Committed state reports `cache`; a materialized Turso query says `cache`
  rather than claiming a live remote view.
* **Granted mount writes**: A descriptor grants `read`, `write`, or
  `read-write`. Activation writes and removals below a granted mount are
  buffered and applied at the commit point after every in-process validation,
  so a failed activation applies none of them. This orders the effect with the
  commit; it is not distributed atomicity (`L-042`, `TM-EFF-006`).
* **Authority is not serialized**: Providers are runtime state. A restored
  process reads its mount descriptors with `attached: false` and fails closed
  below them until the host calls `attach_mount` (`TM-CAP-008`).
* **Path containment**: Mount paths parse into validated segments that reject
  traversal, separators, empty, oversized, and NUL content, and the folder
  provider re-checks links and special files at every segment on every
  resolution (`TM-CAP-007`, `TM-CAP-003`).
* **Ports inside mounts**: `PortContext` gained `stat`, and `search`
  walks a mount subtree node by node under an independent node budget instead
  of materializing it, reporting when a bound truncated the walk
  (`TM-DOS-010`).
* **Lampa mounts the working directory**: The console mounts the current
  directory read-only as `cwd` and accepts `--mount name=path` and
  `--mount-rw name=path`.
* **One console namespace**: Lampa holds no copy of the process root and no
  separate mount browser. It resolves every node (memory, scripts, system
  metadata, or mounted folder) through `discover`, `stat`, and `read`, so
  mounts are represented through the same interface as the rest of the tree.
  Listings are fetched on expand, content on selection and for array-item
  summaries, bounded per directory, and re-resolved on each commit. A `content`
  fact on directory nodes completes the vocabulary the console needs to
  distinguish an array from a map without reading it. Restoring the selected
  row across a commit is now explicit state rather than a side effect of
  holding the whole root.
* **One change stream**: Every transition now returns a `Change` with the new
  version, canonical changed paths, and replayable mutations, folded from one
  source so a live observer and a stored durable event describe the same
  transition. `SvitEvent::Committed(Change)` replaces the payload-free ping,
  and the Turso adapter stopped hand-building a parallel mutation per host
  call. A granted mount write reports its path but carries no mutation: it
  changed an external source, not committed state. Notifications carry paths
  without values, so observers read state back through the API.
* **Precise invalidation**: `Change::touches` is the shared staleness
  predicate (at, below, or above a changed path), so every client invalidates
  identically. Lampa keeps unrelated nodes resolved across a commit, and `r`
  reloads the tree for external mount edits no event can report (`L-045`).
* **Compatibility**: Bumped snapshots to format 7 for the descriptor-only
  `/mounts` schema and the `max_mount_entries` and `max_mount_writes` limits.

## 2026-08-11

* **Single-Svit event persistence design**: Adopted one uniform address-keyed
  transaction event type in a local Turso database. An immutable base plus event
  tail supports deterministic resume, exact-position forks, complete memory
  changes, SQL queries, atomic receipts, on-demand snapshots, and safe history
  cuts. Reasoning events are ordinary tree mutations rather than a second agent
  event domain. Turso transactions own event append, head CAS, projections,
  fork references, and cuts; the portable event contract remains adapter-neutral.
* **Local Turso process store**: Implemented address-keyed base-plus-event-tail
  persistence for host mutations, activations, inbox transitions, deterministic
  resume, hash-validated queries, exact-boundary forks, on-demand snapshots, and
  safe cuts. Head CAS keeps failed stale writes out of both Turso and the local
  process. Control receipts remain explicit follow-up work rather than being
  claimed complete.
* **Durable Svit owner**: Added `Svit::persisted` over the adapter-neutral
  `DurableProcessHandle`. Inbox transitions, model-visible process tools,
  append-only canonical reasoning events, derived messages, and port
  catalog refresh commit through one serialized owner before Svit refreshes its
  read projection.
* **Persistent Lampa instances**: Lampa now creates or resumes
  `svit://local/lampa/{instance-id}` in one shared database below the
  platform-native user data directory. `--instance` selects the address and
  `LAMPA_DB` overrides the database path. Restarting with the same store and
  instance ID recovers committed memory, thread history, and pending inbox;
  different instance addresses remain isolated.
* **Persistence adapter boundary**: Added adapter-neutral `ProcessStore`,
  `DurableProcessHandle`, event-record, and snapshot-record traits. The default
  `TursoProcessStore` implementation is now behind the enabled-by-default
  `persistence-turso` feature; `--no-default-features` compiles the runtime and
  contracts without Turso, while `turso-mount` can be selected independently.
* **Everruns values at the boundary**: Removed Svit's public `AgentModel`
  wrapper. A `Reasoner` now pairs the provider-visible model ID with the
  Everruns `Provider`, including `OpenAI` configuration, and constructs the
  credential-free `ModelSpec` at the host boundary.
* **Facade for ordinary calls**: Native one-shot `llm` execution now uses the
  `everruns::Agent` facade. Only the process-owned loop uses `everruns-host`,
  because it must install Svit's canonical process-backed `EventLog`.
* **Compact host assembly**: The process-owned loop now seeds its harness,
  agent, and resumable session through Everruns' `single_session` builder.
* **Svit-owned prompt**: Removed the independent agent name and public
  `system_prompt` configuration. The process address now identifies the
  Everruns harness and agent. Svit composes its own base prompt, including
  durable memory-tree guidance, appends optional application `instructions`
  inside an `<instructions>` block, persists instructions separately, and
  recomposes fork prompts for the child address. Agent state advanced to
  `svit-thread@6`.
* **Reasoner boundary**: Replaced independent model/provider setters with one
  `Reasoner` value across Svit and model-backed ports. The public error is
  now `SvitError`, avoiding agent terminology in the configuration API;
  ports remain separate explicit host capabilities.
* **Thread projection**: Renamed the durable public `/agent` projection to
  `/thread`, renamed the internal adapter and runnable example around reasoning,
  advanced thread state to `svit-thread@6`, and advanced snapshots to format 6.
* **Lampa value previews**: Shallow container previews now show bounded scalar
  child values while keeping nested containers summarized by kind and item
  count.
* **Lampa mouse selection**: Plain left clicks on visible memory rows now map
  through the current list viewport and update the selected value preview.
* **Port extensions**: Split each port into its own module
  and replaced the closed configuration switch with host registration through
  `Port` and `PortExtension`, following Bashkit's later-wins rule.
  The common boundary bounds JSON input/output and exposes committed reads only.
* **One port setup path**: Removed the parallel native setup and
  custom-transport builder operations. Hosts always attach one `Ports`
  registry through `ports`; `Ports::standard()` marks the complete set
  for reasoner resolution during Svit construction. The standard research set
  grants unrestricted HTTP destinations, while `with_http_allowlist`
  attenuates that grant and later registrations win.
* **Lampa port catalog**: Attached the standard ports to Lampa.
  Svit's standard registry derives `llm` and `spawn` from its reasoner;
  Lampa supplies no HTTP policy. Svit owns the reusable redirect-denying,
  response-bounded reqwest transport.
* **Svit host contract**: Committed transitions publish notifications rather
  than process state. Hosts obtain owned value/version observations through an
  atomic Svit operation and cannot retain the mutable process tree. `Inbox` is
  the input sink; `Outbox` and `Events` are explicit independent observers over
  private stream implementations. Terminal failures use the event observer with
  sanitized diagnostics. Lampa consumes this contract instead of polling or
  maintaining runtime configuration.
* **Lampa host boundary**: Removed the standalone direct-`Process` script
  runner. Lampa now has one mode: configure a Svit instance and present its
  lifecycle, events, inbox, and outbox.
* **Lampa list labels**: Array rows now show bounded scalar text, identifying
  object fields when available, and container summaries otherwise.
* **Lampa tree viewport**: The memory tree now persists its visible window so
  mouse selection does not recenter lower rows. Initial expansion stops at the
  root, leaving top-level process sections closed.
* **Lampa Markdown transcript**: Conversation text now uses Tuika's Markdown
  formatting at the panel width, and Lampa's terminal backend emits bare web
  URLs as OSC 8 hyperlinks.

## 2026-08-10

* **Everruns main**: Moved the workspace dependency from Everruns 0.17.25 to
  the upstream `main` branch; `Cargo.lock` fixes the reviewed source commit.
* **Host abstractions**: Replaced the retired runtime compatibility surface,
  writable message store, event bus, and driver registry with
  `everruns-host` `HostBackends`, the coherent `EventLog`/`EventReader` SPI,
  and separate `ModelSpec`/`Provider` configuration.
* **Canonical replay**: Advanced agent state to `svit-agent@4`, adopted the
  initial `session.started` event, and reject resumed event streams whose
  session, IDs, or contiguous sequence violate the event-log contract.

## 2026-08-09

* **Everruns loop engine**: Replaced Agentyk with Everruns 0.17.25 behind the
  process-owned `svit::Svit` API. Svit supplies the Everruns runtime with a
  process-backed event bus, message store, and typed process capability.
* **Durable projection**: Advanced agent state to `svit-agent@3`. Canonical
  Everruns events and their exact derived message projection commit under
  `/thread` and are revalidated on resume.
* **Provider surface**: Added `AgentModel` for the deterministic Everruns
  simulator, Everruns' OpenAI Responses driver, and host-provided Everruns
  driver registries. Removed the `svit-agentyk` adapter and Lampa's custom
  Responses driver.
* **Dependency boundary**: Recorded `L-039` for Everruns' unconditional,
  unused fetch, Bash, and A2A dependency graph. Audit and license exceptions
  are exact and temporary; Svit registers none of those capabilities.
* **Consumer migration**: Ported Lampa, both support-agent examples, native
  model/spawn executables, integration tests, and runnable examples to the
  process-owned Everruns path.

## 2026-08-07

* **Ports**: Added `/ports/search` and `/ports/jq` over
  committed process text and explicit JSON, with no shell or ambient host
  interface.
* **Port discovery**: Added host-managed `/ports` manuals derived from
  installed native implementations, including schemas, output contracts,
  effect classes, and limits. Resume refreshes the catalog from current host grants.
* **Explicit effects**: Added default-deny, host-allowlisted HTTP plus optional
  host-routed transport and a fixed host-selected `llm` tool. Both remain
  outside Svit activation transactions and replay guarantees.
* **Child execution**: Named process creation `spawn` rather than overloading
  transactional script `exec`; it forks committed state, runs one child turn,
  rejects duplicate local addresses, and exposes child snapshots to the host.
* **Tool security**: Added `TM-DOS-008`, `TM-ESC-003`, `TM-EFF-005`,
  `TM-FORK-002`, and `TM-CAP-004` with focused reasoning-loop evidence for limits,
  host isolation, effect grants, fork lineage, and network policy.
* **Tool limitations**: Recorded the bounded jq subset, non-transactional
  HTTP/model effects, and the non-durable local child registry as `L-035`
  through `L-037`.
* **Dependency review**: Added direct jaq, regex, and URL dependencies for the
  native implementations; no shell runtime is included.
* **Compatibility**: Advanced process snapshots to format 5 for the durable
  `/ports` port catalog; agent state remains `svit-agent@2`.

* **Lampa**: Added persistent inbox/outbox chat, complete committed process
  memory, and JSON item-preview panels with headless UI evidence.
* **Agent ownership**: Added `svit::Svit` as the process-owning reason/act
  API, with Agentyk as its internal loop engine rather than an external agent
  that consumes Svit as a capability.
* **Process lifetime**: Added `Svit::start`, cloneable `Inbox` handles,
  completed-turn outbox listeners, and blocking drain/join. There is no
  separate entrypoint message.
* **Durable inbox**: Host sends commit to `/inbox` before waking the loop;
  successful turns acknowledge the exact observed head and failures retain it.
* **Message envelope**: Inbox and live outbox use Agentyk `Message` values with
  ordered `ContentPart` values rather than plain input and `TurnResult` output.
* **Runtime projection**: `/thread` now exposes the configured system prompt,
  event-derived message history, and canonical Agentyk events through the
  ordinary read-only runtime surface. Agent state format advanced to
  `svit-agent@2`.
* **Durable thread**: Added host-managed, guest-readable `/thread` state so
  snapshots, restores, and forks carry the committed conversation event log.
* **Subagents**: Defined a subagent as a Svit agent built around a forked child
  process; child turns inherit committed history and isolate future mutation.
* **Consumer example**: Added credentialed `support-agent-svit`, using
  `gpt-5.6-terra` through one process-owned Svit inbox and outbox. Deterministic
  lifecycle, snapshot, and fork evidence remains in the test suite.
* **Audit boundary**: Added `TM-AUD-001` and executable evidence preventing
  guest scripts and model tools from rewriting durable replay state.
* **Compatibility**: Bumped snapshots to format 4 for the `/thread` root node.
* **Limitations**: Recorded the one-thread-per-process constraint and the
  non-atomic boundary between agent event commits and external model/tool calls.

## 2026-08-06

* **Agent authority**: Added an attenuated Agentyk capability mode that exposes discovery, reads, and only host-allowlisted scripts; generic mutation remains available only through the explicit full-access constructor.
* **Support commit contract**: Bound support retrieval and commit to a host-issued request ID, derived source and ticket data from process state, rejected duplicate or policy-invalid commits atomically, and made the validated committed answer authoritative over model final text.
* **Security evidence**: Added `TM-CAP-002` with focused adapter and deterministic simulated-agent tests for tool attenuation, script denial, request-binding rollback, idempotency, provenance, deterministic ticket policy, and committed response rendering.
* **Snapshot mounts**: Added bounded, read-only construction-time imports for
  real UTF-8 folders and host-selected Turso query rows under `/mounts`.
* **Authority boundary**: Mounts persist values, kind, and mode but never host
  paths, database connections, query capability, or other live authority.
  Folder imports reject symbolic links and special files.
* **Evidence**: Added focused link-rejection and read-only rollback tests plus
  an executable example that reads both mount kinds and verifies deterministic
  results.
* **Consumer example**: Moved support documents from embedded process memory to
  a real folder snapshot and added Turso-backed account context; the support
  search script consumes both mounts before the model commits its response.

## 2026-08-05

* **Process namespace**: Adopted the conventional `/memory`, `/lib`, `/tasks`, `/inbox`, `/children`, `/mounts`, and `/system` hierarchy. Deferred top-level nodes are validated as empty and read-only rather than claiming unimplemented behavior.
* **Builder vocabulary**: Replaced the initial `script(name, script)` builder method with `library(name, script)` so process assembly maps directly to `/memory` and `/lib`.
* **Generic operations**: Unified Rust, agent-tool, and Svit Lisp access as `discover`, `read`, `write`, `remove`, and `exec` over absolute process paths. Library entries now use the same typed write and remove boundary as memory instead of separate post-build script APIs.
* **Nested execution**: Svit Lisp 2 adds transactional named-script `exec`; nested calls share working state and the outer deadline, roll back on failure, and are independently depth-bounded by `max_exec_depth`.
* **System discovery**: Added validated runtime metadata for logical identity, generic API operations, limits, fork lineage, language and snapshot format, the empty capability set, and buffered outbox. Logical identity is explicitly marked unauthenticated.
* **Compatibility**: Bumped snapshots to format 3 because the canonical root schema now includes the conventional hierarchy and system metadata; formats 1 and 2 restore fail closed.
* **Language identity**: Adopted `.svit-script` for standalone Svit Lisp source and virtual script-library diagnostics, reserved `.svit` for an unimplemented future manifest format, and kept Ketos as an interpreter implementation detail.
* **Runtime replacement**: Replaced Luau through `mlua` with the pure-Rust Ketos interpreter and defined the versioned [Svit Lisp Runtime](runtimes/lisp-runtime.md).
* **Guest contract**: Separated lexical variables from durable process state through explicit generic operations; added immutable typed maps and arrays plus bounded log and message functions.
* **Security boundary**: Installed null I/O and a module loader that rejects every Ketos module, created a fresh interpreter for every activation, and retained one post-validation commit point.
* **Limits**: Adopted Ketos wall-time, stack, namespace, syntax, integer, and abstract-memory restrictions. Recorded the absence of deterministic instruction fuel and allocator byte caps as limitations rather than preserving Luau-specific names.
* **Dependency review**: Recorded Ketos 0.12's unconditionally declared, obsolete REPL dependency stack as `L-025`; audit exceptions are exact and limited to crates that Svit does not expose.
* **Compatibility**: Bumped snapshots to format 2 because stored scripts and serialized limit semantics changed; format 1 restores fail closed.
* **Evidence**: Migrated unit, integration, protocol, documentation, CLI, and executable-example coverage to Lisp, including rollback, replay, fork isolation, module denial, fresh globals, and every activation buffer limit.

## 2026-07-31

* **VAST semantics**: Named and specified Versioned Atomic State Transitions as the control protocol's per-process concurrency and commit model without changing the `svit-control@1` wire identifier or extending the distributed ownership claim.
* **Protocol maintenance**: Adopted major-version negotiation, capability-gated evolution, additive-field compatibility, canonical schema and metadata artifacts, drift guards, conformance vectors, and trusted tenant partitioning requirements after comparing Mira and ACP. Added executable compatibility and exact wire-shape tests; schema generation and remote initialization remain required before wire stabilization.
* **Control protocol**: Added versioned multi-client activation envelopes, linearizable per-process version checks, bounded retry receipts, explicit conflict outcomes, public protocol documentation, and concurrent-client evidence. Transactions stop at the process root and outbox; external systems remain outside the atomic boundary.
* **Documentation**: Separated the public [Svit vision](../docs/vision.md) from the internal [research proposal](research/proposal.md), preserving detailed hypotheses, alternatives, experiments, and open decisions in the knowledge bundle.
* **Delivery**: Defined `main` as a curated semantic history, made pull requests optional coordination artifacts that squash-merge when used, and prohibited unstable pull-request references in release-facing records.
* **Implementation**: Added the first executable Rust slice with transactional Svit Lua activations, one state root, named self-authored scripts, buffered message intents, typed hooks, snapshots, replay, and isolated forks.
* **Examples**: Added deterministic examples for durable memory, self-authored libraries, atomic rollback, forked research, sandbox denial, and execution limits.
* **Evidence**: Added unit, integration, rollback, replay, fork, snapshot-tamper, heap-limit, diagnostic, and sandbox tests. Threat statuses now distinguish mitigated, partial, required, and not-applicable controls.
* **Creation**: Established the OKF v0.2 bundle and maintenance contract.
* **Scope**: Recorded the initial transactional process vertical slice in [Architecture](foundations/architecture.md), [Process Model](foundations/process-model.md), and the original Lua runtime contract, now superseded by the [Svit Lisp Runtime](runtimes/lisp-runtime.md).
* **Security**: Added the initial [Threat Model](security/threat-model.md) and [Security Testing](security/security-testing.md) requirements without marking unimplemented controls as mitigated.
* **Operations**: Defined the initial [Testing Strategy](operations/testing.md) and [Limitations](operations/limitations.md).
