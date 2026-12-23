---
type: Threat Model
title: Threat Model
description: Initial assets, trust boundaries, threats, required controls, and stable identifiers.
tags:
  - svit
  - security
  - threats
---

# Threat Model

## Status

Living document. Controls are `REQUIRED` until implementation and regression
tests demonstrate them. This document does not claim the initial runtime is
ready for hostile production multi-tenancy.

## Actors and assets

Threat actors are malicious or buggy guest scripts, model output, agent-event
payloads, inputs, snapshots, messages, and callers attempting cross-process access.

Protected assets are host CPU and memory, host filesystem and network,
environment and credentials, runtime availability, process state, other
tenants, identity material, audit integrity, and snapshot integrity.

## Trust boundaries

```text
UNTRUSTED                         TRUSTED RUST CORE
script / input / snapshot  --->  validation + limits + transaction
                                         |
                                         v
                                  restricted Lisp VM
                                         |
                                         v
                                staged values and intents
                                         |
                                         v
                                  validate then commit
```

The Ketos VM executes untrusted content inside the trusted host process. Memory
safety from Rust and interpreter sandboxing reduce risk but do not constitute a
formal same-process isolation proof. A production deployment should add a Wasm
or OS process boundary until stronger evidence exists.

## Threat ID management

IDs use `TM-<CATEGORY>-<NUMBER>` and are never reused. Deprecated threats keep
their ID. A mitigation includes a nearby code comment:

```rust
// THREAT[TM-ESC-001]: Guest code must not reach ambient host APIs.
// Mitigation: construct the guest library from an explicit allowlist.
```

The same ID appears in at least one focused test before status changes to
`MITIGATED`.

| Prefix | Category |
| --- | --- |
| `TM-DOS` | Resource exhaustion |
| `TM-ESC` | Sandbox escape |
| `TM-INF` | Information disclosure |
| `TM-ISO` | Cross-process and cross-tenant isolation |
| `TM-CAP` | Capability forgery or amplification |
| `TM-AUTH` | Identity, authentication, and authorization |
| `TM-MSG` | Messaging integrity and availability |
| `TM-SNAP` | Snapshot integrity, restore, and rollback |
| `TM-FORK` | Fork isolation and authority inheritance |
| `TM-EFF` | Atomicity and external-effect ordering |
| `TM-INT` | Panics and diagnostic disclosure |
| `TM-AUD` | Audit and replay integrity |
| `TM-PERS` | Durable event integrity and atomicity |
| `TM-SUP` | Interpreter and dependency supply chain |

## Initial threats

| ID | Threat | Required control | Status |
| --- | --- | --- | --- |
| `TM-DOS-001` | Infinite or expensive guest computation monopolizes a worker | Per-activation execution deadline plus independent outer containment | PARTIAL: Ketos deadline test passes; deterministic fuel and an outer supervisor remain required |
| `TM-DOS-002` | Guest allocations exhaust host memory | VM memory estimate and bounded conversion before allocation/commit | PARTIAL: guest-memory and conversion tests pass; the estimate is not an allocator byte cap |
| `TM-DOS-003` | State, output, logs, scripts, or outbox grow without bound | Independent byte/count/depth limits with fail-closed accounting | PARTIAL: configured limits exist; aggregate output cases remain |
| `TM-DOS-004` | Client request ids grow the control receipt cache without bound | Independent hard receipt-count maximum and eviction | MITIGATED for the in-memory controller |
| `TM-DOS-005` | Oversized encoded control requests exhaust memory before value validation | Transport byte cap before deserialization plus decoded value limits | REQUIRED: no transport adapter exists |
| `TM-DOS-006` | Nested script execution resets the wall-time budget or exhausts the native stack | Shared activation deadline plus an independent hard nested-exec depth | MITIGATED for Svit Lisp nested `exec` |
| `TM-DOS-007` | Importing a hostile folder or SQL result exhausts host resources before process validation | Incremental entry/text bounds and an outer host deadline for SQL execution | PARTIAL: materialized data is bounded; SQL execution has no mount-owned deadline |
| `TM-DOS-008` | A model-authored port request or standard-library evaluation monopolizes CPU, memory, or output | Port JSON input caps; persistent and model-visible output validation; linear-time bounded regex search; jq filter/result caps with recursive and generator constructs rejected | PARTIAL: an activation-local HTTP response may exceed the durable value envelope so it can be reduced before commit; its in-memory cost is `L-048`, while extension CPU work and jaq still require native-process outer containment |
| `TM-DOS-010` | A hostile or huge mount source exhausts host resources through listing, leaf reads, or a subtree walk | Per-listing entry cap, per-leaf text cap enforced before materialization, an independent node budget for mount search, and a bounded console listing | PARTIAL: listing, leaf, and search bounds have executable evidence; aggregate per-activation mount I/O and wall-time budgets remain |
| `TM-DOS-011` | Build-time compilation of a hostile script hangs or exhausts the Rust build process through macro or constant evaluation | Compile in a fresh restricted Ketos interpreter with the standard Svit execution, stack, namespace, memory, integer, and syntax limits | PARTIAL: focused macro-expansion deadline evidence passes; native-process outer containment remains required |
| `TM-DOS-012` | Guest or host writes accumulate an unbounded committed root one bounded value at a time | Aggregate node and text-byte limits measured over the whole root at the same boundary that validates a commit, restore, or fork | MITIGATED for the committed process tree; mount content is external and bounded separately |
| `TM-DOS-009` | A hostile event, replay tail, fork chain, or query exhausts storage-process resources | Event byte cap, replay/fork/query count limits, bounded query text, and reference-checked envelope reclamation at every cut | PARTIAL: focused event-query and cut-reclamation evidence passes; aggregate database size, snapshot bytes, and wall-time budgets remain |
| `TM-ESC-001` | Guest reaches filesystem, network, environment, modules, FFI, or host processes | Fresh VM, null I/O, null module loader, typed host functions, and denial tests | MITIGATED for the Svit Lisp API |
| `TM-ESC-002` | Malformed guest value exploits interpreter/Rust conversion | Immutable typed containers, total conversion over supported types, checked sizes, and fuzzing | PARTIAL: unsupported-function and boundary tests pass; fuzzing remains |
| `TM-ESC-003` | A model-authored port request reaches the host filesystem, executable search path, or inherited environment | Ports accept only committed process values or explicit JSON and expose no shell, filesystem, process, or environment interface; Svit Lisp data functions have no host authority | PARTIAL: focused tests pass; the surrounding agent runtime remains native in-process code |
| `TM-ESC-004` | Build-time script compilation evaluates a guest macro or constant with ambient host I/O or module authority | Fresh compiler interpreter with null I/O and a null module loader | MITIGATED for `svit_script!` compilation |
| `TM-ESC-005` | An untrusted dispatch name reaches a function outside the caller's intended handler set or converts a hard failure into ordinary data | Ephemeral tables accept only explicit unique name/function pairs; unknown names fail closed; safe dispatch propagates restriction, execution, resource, and port-suspension failures | MITIGATED for Svit Lisp dispatch tables |
| `TM-INF-001` | Diagnostics reveal host paths, backtraces, pointers, or dependency internals | Domain errors, source-level sanitization, and diagnostic byte cap | PARTIAL: focused test passes; broader fuzzing remains |
| `TM-ISO-001` | State or globals leak between processes or activations | Fresh VM and process-owned committed root; cross-process invariant tests | MITIGATED for the in-memory process API |
| `TM-EFF-001` | Failed activation or host write/remove leaves process state partially committed | One validation and commit point per transition; rollback tests for every failure class | PARTIAL: activation and host mutation rollback cases pass; interpreter-panic containment remains required |
| `TM-EFF-002` | Concurrent clients overwrite state derived from the same process version | Mandatory version CAS at the process serialization point | MITIGATED for the in-memory controller |
| `TM-EFF-003` | Retrying after a lost response commits an activation twice | Scoped request id, bounded terminal receipts, and version CAS after eviction | MITIGATED for the in-memory controller; durable result replay is not implemented |
| `TM-EFF-004` | Two hosts concurrently commit the same logical process version | Durable ownership lease and fencing token checked by storage | REQUIRED: the reference controller is single-host only |
| `TM-EFF-006` | A mount write applies while the activation that requested it rolls back | Mount writes and removals are buffered during the activation and applied at the commit point after every in-process validation; a failure applies none of them | PARTIAL: ordering and rollback evidence passes; a crash between the applied mount write and the root swap is L-042, and external sources cannot join the transaction |
| `TM-EFF-005` | Retried or failed HTTP and nested model tools duplicate non-transactional external effects | Explicit host grants, bounded calls, result replay within one activation, documented transaction boundary, and host idempotency/reconciliation policy | PARTIAL: persisted model-authored script integration proves one host-authorized HTTP call across guest suspension/replay, including rollback of guest state after a later failure; durable effect receipts across persistence conflict or process recovery are not implemented |
| `TM-MSG-001` | Guest forges sender identity or nondeterministic message IDs | Host-derived sender and deterministic IDs; delivery remains out of scope | MITIGATED for buffered intents |
| `TM-MSG-002` | Failed, concurrent, or crash-interrupted inbox acknowledgement drops, reorders, or re-runs input | Host-only enqueue plus exact-head acknowledgement after a successful turn, with complete-root validation before commit; a durable owner commits the acknowledgement with the answered turn's `turn.completed` event | MITIGATED for the in-memory process API and local Turso Svit owner |
| `TM-SNAP-001` | Malformed snapshot bypasses state invariants | Versioned decoder, complete revalidation, size cap, and fuzzing | PARTIAL: format, hash, limit, trailing-data, and size controls exist; fuzzing remains |
| `TM-SNAP-002` | Snapshot hash is mistaken for authenticity | Document hash as integrity only; future authenticity requires host signatures | OPEN |
| `TM-FORK-001` | Child writes mutate parent or sibling | Isolated committed roots, empty child outbox, and fork tests | MITIGATED for the in-memory process API |
| `TM-FORK-002` | `spawn` amplifies parent authority or aliases parent state | Fork committed state through `Process::fork`, supply child model authority separately, reserve child addresses, and retain isolated child snapshots | PARTIAL: focused isolation and lineage evidence passes; durable supervision and capability attenuation are not implemented |
| `TM-FORK-003` | A history cut removes an event boundary still needed to restore a fork | Transactional fork-reference index; refuse parent cuts until each child is detached by its own snapshot cut | MITIGATED for the local Turso process store |
| `TM-CAP-001` | A string or reflected value forges authority | Mounts expose persistent values and host-attached typed providers only; a guest-visible name selects a mount but never constructs one, and access is checked against the committed descriptor | MITIGATED for the virtual mount API |
| `TM-CAP-002` | A model uses generic mutation or an unintended script beyond its domain workflow | Svit does not attenuate the reasoning loop with model-specific operation or script allowlists: it receives the complete generic process surface. This does not trust guest source, inputs, values, or interpreter safety; those remain untrusted at every language boundary. Host authority enters only through explicitly attached ports and mounts. | OUT OF SCOPE |
| `TM-CAP-003` | A folder mount escapes its configured root through a link or special file | Host-only root selection, per-segment link and special-file rejection on every resolution, bounded UTF-8 reads, and no guest-visible handles | PARTIAL: encountered links are rejected on read, listing, and write; concurrent source-tree replacement is caller-controlled |
| `TM-CAP-004` | A model-supplied URL widens the network authority selected by the host | Individually registered allowlisted or explicitly unrestricted HTTP policy, URL validation, redirect refusal in the reusable transport, persistent/model-visible value validation, and policy integration tests | PARTIAL: compile-fail evidence keeps the standard bundle unavailable; unrestricted and attenuated policy plus reqwest redirect evidence pass; the research transport intentionally permits unbounded activation-local response bodies (`L-048`), so unrestricted research hosts accept SSRF and memory-pressure exposure by design, while custom transport DNS and redirect enforcement remains a host responsibility |
| `TM-CAP-005` | A forged or stale `/ports` catalog is mistaken for current host authority | Host-only projection from attached ports, refresh on every build/resume, descriptive-only semantics, and exact-catalog tests | MITIGATED for volatile and local Turso Svit owners |
| `TM-CAP-007` | A guest path escapes its mount root through traversal, separators, or depth | Mount paths are parsed into validated segments that reject `.`, `..`, empty, oversized, separator, and NUL content before any provider observes the request | MITIGATED for the mount path parser |
| `TM-CAP-008` | Restoring a snapshot silently restores live external authority | Providers are runtime state and are never serialized; a restored mount reads its descriptor with `attached: false` and fails closed until the host reattaches it | MITIGATED for the in-memory process API |
| `TM-CAP-006` | A host port extension receives process mutation or ambient capability merely by being dispatched | Explicit host-only registration and a `PortContext` limited to committed reads and discovery; extra authority must be deliberately captured by trusted host code | MITIGATED for the Svit-supplied context; extension implementations remain trusted native code |
| `TM-AUTH-001` | Client-controlled identifiers are mistaken for authenticated identity or a tenant boundary | API and docs distinguish identifiers from identity; a future transport authenticates and authorizes before tenant-scoped receipt lookup | REQUIRED |
| `TM-INT-001` | Panic crosses the activation boundary or poisons committed state | Panic containment outside guest transaction and unchanged-state tests | REQUIRED |
| `TM-AUD-001` | Guest code or model tools rewrite durable thread history or diverge its presentation from canonical events | Bounded `/thread` metadata, process-partitioned paged `EventLog`, immutable event blobs, session/ID/sequence validation, and durable-fork prefix tests | MITIGATED for volatile and local Turso Svit owners |
| `TM-AUD-002` | A retention cut silently removes canonical history the loop still needs, or one process reclaims history another still reads | Cuts are explicit host policy at a positive boundary inside the committed range, refused unless a compaction checkpoint already replaced the prefix and no fork inherits it; the boundary is durable so appended sequences never reuse a reclaimed one | MITIGATED for volatile and local Turso Svit owners |
| `TM-PERS-001` | Corrupted, reordered, deleted, or spliced persisted events reconstruct attacker-selected state | Content-addressed blobs, one base-bound hash chain over transaction and canonical event journal entries, stable positions, atomically published and fully validated recovery checkpoints, typed reduction of every tail record, and complete root/resulting-root validation at bounded recovery boundaries | PARTIAL: event and checkpoint corruption plus resume/reducer evidence passes; authenticated storage and systematic fault injection remain |
| `TM-PERS-002` | A failed or concurrent durable append publishes a partial event, projection, head, or in-memory state | One immediate Turso transaction plus address-head compare-and-swap shared by transactions and canonical events; publish the prepared process only after commit | MITIGATED for the local Turso process store |
| `TM-INF-002` | A run recording leaks provider credentials or request secrets | A recording identifies a model request by a conversation digest and an HTTP request by method, URL, and body digest; request headers, endpoints, and provider auth are never stored. Responses are stored in full and remain caller-protected data | MITIGATED for `svit::Recorder` |
| `TM-AUD-003` | A forged, oversized, or stale recording drives a replayed process | Recordings are untrusted input: size-bounded before parsing and format-checked; replayed responses pass the same tool, port, and commit validation as live ones; a request the recording does not hold fails closed as divergence instead of falling back to the network | MITIGATED for `svit::Replay`; recordings are not authenticated |
| `TM-CAP-009` | A script or model reads a host credential, or sends it outside the service it was granted for | `HttpSecrets` binds each value to a name and URL scope; guests name it in a header (`{"secret": name}`) and never receive it; `http` substitutes it only inside its scope, also under unrestricted HTTP, and replaces any copy in response headers and body before the script sees it; `/ports/http` lists names and scopes only; `Debug` omits values | MITIGATED for the `http` port; recordings keep raw responses, and a script can still misuse the secret against its own scope |
| `TM-CAP-010` | An MCP server attached with `svit --mcp` receives host secrets, floods the host, or exposes tools the person did not attach | The server is host code the person names on the command line; it starts with a cleared environment (`PATH`, `HOME`, `LANG`, `TMPDIR`, plus `--mcp-env` names); only tools listed at start become ports, with validated names; responses are bounded to 4 MiB per message and 60 s per call; stderr is discarded and errors are capped | MITIGATED for `svit --mcp`; the server itself runs with the person's OS authority |
| `TM-CAP-011` | A guest or model approves its own grant, or a stale approval outlives its revocation | Approvals are a host file beside the instance database, written only by `svit grant`/`revoke` (instance IDs validated, atomic rename); never part of process state, snapshots, or `/ports`; read on every `send` and `serve` start, and `serve` restarts when the file changes; approved HTTP is allowlisted, and secrets store an environment variable name, not a value | MITIGATED for the `svit` CLI; anyone who can write the instance directory can approve grants |
| `TM-INF-003` | The `svit serve --inspect` page exposes process state beyond the local user, or lets another web origin read or change it | Bound to 127.0.0.1 only; requests whose `Host` is not the loopback address and port are refused (DNS rebinding); `GET` only, with every route answered by the read-only `read`, `ls`, or `log` tools; the page sets untrusted values through `textContent` under a same-origin CSP | MITIGATED for the inspector; other local users on the same host can still read it |
| `TM-SUP-001` | Vulnerable interpreter or dependency compromises the boundary | Lockfile, pinned toolchain, audit/deny/vet gates, and defense-in-depth isolation plan | REQUIRED |

## Security claims for the initial slice

The slice may claim a specific property only when its implementation and test
are present. It must not claim formal proof, production-grade multi-tenancy,
authenticated messaging, exactly-once delivery, secret isolation under native
memory compromise, or safe migration between mutually untrusted hosts.

## Caller responsibilities

Until a production supervisor exists, callers must enforce outer wall-clock
timeouts, decide whether native in-process execution is acceptable, protect
snapshot storage, and avoid treating process addresses as authenticated
principals. Callers must not execute external actions directly from buffered
message intents without their own authorization and idempotency policy.
