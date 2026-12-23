---
type: Decision
title: Running and Simulating Svit
description: Plan to make Svit headless, journal-first, and simulation-native, with status per phase.
tags:
  - svit
  - architecture
  - simulation
  - events
---

# Running and Simulating Svit

## Status

Accepted 2026-12-23. P0 to P3 implemented; P4 partly implemented; P5 and P6 open.

## Problem

The only interactive way to run Svit was the Lampa TUI. It was slow to change
(recompile, restart, reload) and fragile, because the public API hands a host
several partially ordered streams: `SvitEvent::{Committed, CanonicalEvent,
Message, Failed}`, a transient `Outbox`, bounded `recent_*` history reads, and
owned reads after each commit. Every client re-merges them; Lampa and the
personal-agent eval both carry that logic. `svit-cli` hit the same race on its
first test: a reply arrived on the outbox before the events that preceded it.

Storage no longer has this split. Since 2026-10-19 process transactions and
canonical Everruns events share one journal per process with one position and
hash chain ([persistence](../foundations/persistence.md)). Only the API still
exposes two owners of truth.

## Decision

Four concepts replace the single `Svit` struct as the runtime's organizing
model; the journal is the only thing they share.

| Concept | Owns |
| --- | --- |
| Process | Memory tree, `/lib` scripts, limits, version, snapshot, fork |
| Journal | Total order of inputs, recorded observations (model and port results), commits, definition changes, outcomes |
| Driver | The next-step decision; the Everruns loop is one driver |
| World | Ports, mounts, the user, clock, secrets; live, replayed, or simulated |

Consequences:

- Observation is one durable cursor, `subscribe(from_position)`. Conversation,
  turn, and tool views are library folds over journal entries, not channels.
- Every nondeterministic input is recorded, so replay, fork-at-step, model
  comparison, and offline CI over real-model transcripts use one mechanism.
- Every surface (CLI, MCP, web inspector, optional TUI) is a client of the
  journal. The CLI is agent-first: JSON lines, no terminal UI.
- Port authority (a host grant, a secret handle) separates from port behavior
  (an agent-authored definition), so new integrations need no Rust rebuild.

## Phases

| Phase | Scope | Done when | Status |
| --- | --- | --- | --- |
| P0 | `svit` CLI over the current API | A coding agent runs a session and checks memory with no TUI | Implemented |
| P1 | Journal cursor; retire `SvitEvent`/`Outbox` split | CLI and eval use only the cursor | Implemented: CLI, Lampa, eval, spawn, and examples read the journal; broadcast channels removed |
| P2 | Record and replay model and port results | A recorded eval case replays offline in CI | Implemented: `Recorder`/`Replay`, `svit send --record/--replay`, and a checked-in real-model session replayed by CI; the eval adopts it in P3 |
| P3 | Worlds and `svit sim` extracted from the eval | The eval runs through `svit sim` with an unchanged score | Implemented: `svit-sim` (runner, `World`/`User` traits, `JsonWorld`, `ModelUser`, checks) and `svit sim`; the eval runs through `svit_sim::run`. On `meta/muse-spark-1.3`, one run each: 0.894 before the move, 0.924 after, with per-task swings in both directions (run-to-run noise, not a measured change) |
| P4 | Daemon, MCP, web inspector, hot reload | An instruction or Lisp port edit shows in the next turn within 2 s | Implemented: `svit serve` (MCP on stdio) with `--watch-lib` and `--watch-instructions`, tested under the 2 s budget; `--inspect <port>` serves a read-only loopback page over the same `read`, `ls`, and `log` answers |
| P5 | Script-defined ports, secret handles, grant approval, MCP servers as ports | The GitHub integration flow works end to end with threat entries and tests | Implemented: `HttpSecrets` (TM-CAP-009) and `svit --secret`; a test has an agent write `/lib/github` and call it with a token it never sees. `svit --mcp` attaches a stdio MCP server's tools as `<name>.<tool>` ports (TM-CAP-010); `svit grant`/`revoke` approve HTTP roots, secrets, and MCP servers per instance outside the process, and a running `serve` picks them up (TM-CAP-011) |
| P6 | Driver trait; experimental no-loop and Lisp-loop drivers | One scenario runs under two drivers | Implemented in `svit-sim`: `Driver` with `Everruns` and `LispLoop` (the loop as `/lib/agent-loop` over the `llm` port), `svit sim --driver`. A test grades one scenario under both; live on gpt-6.1-terra a refund scenario scored 1.0 under both with the same three world calls. The no-loop driver is `svit serve` driven by an outside agent. `Svit` itself still embeds the Everruns loop |

Lampa is kept and rebuilt on journal folds (decided after P6): its whole state
is one fold over journal entries, shared by the startup backfill and live
updates, with no separate history reads or local echo.

## Alternatives considered

- Better clients over the current API: rejected, each client would repeat
  Lampa's stream re-merging.
- Svit as an Everruns capability hosted by agentd: deferred to after P2. It
  removes Svit's loop but also its atomic turn commit and research freedom.
- No loop in Svit (an MCP process server driven by any agent) and the loop as a
  Lisp program: kept as P6 experiments, since both become drivers.

## Risks

- Recorded request digests diverge when Everruns changes prompt assembly;
  divergence is reported as a result, and the driver version is recorded.
- Agent-authored ports are a new attack surface; they need threat IDs, an
  attenuating grant model, and secret handles before P5 ships.
- Recording model responses grows the journal; recorded observations may need
  their own retention.
