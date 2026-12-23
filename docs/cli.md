# Command line

`svit` runs and inspects persisted Svit processes from a shell. Every command
prints JSON, one value per line, so the same commands serve a person, a script,
and a coding agent.

```console
cargo install --locked --path crates/svit-cli
OPENAI_API_KEY=... svit send "Remember that the release color is blue."
svit read /memory
svit ls /lib
```

## Instances

An instance is one durable process with its own local store. Instances live in
`.svit/instances/<id>/` under the current directory. Set `SVIT_HOME` or pass
`--home` to choose another home, and `--instance <id>` (or `-i`) to choose the
instance. The default instance is `default`. A first `send` or `write` creates
it.

## Commands

| Command | Output |
| --- | --- |
| `send <text>` | Commits a user message, runs the turn, and streams its journal entries as `commit` and `event` lines, then a `reply` line. Exits non-zero with a `failed` line if the turn fails. |
| `log [--after <pos>] [--limit <n>]` | Journal entries in order: commits with their paths, events with their type and any message. |
| `ls [path]` | Child names under a path, default `/`. |
| `read <path>` | The committed value and process version. |
| `stat <path>` | Node facts: kind, size, mount access, locality. |
| `write <path> <json>` | Commits one value; prints the new version and changed paths. |
| `rm <path>` | Removes one value. |
| `exec <path> [json]` | Runs one `/lib` script activation; prints output, version, changed paths, and logs. |
| `snapshot` | The canonical process snapshot. |
| `instances` | Instance IDs under the home. |

## Authority

`send` grants no ports unless asked. Add `--grant http`, `--grant llm`, or
`--grant spawn` for each port the turn may use; `http` is unrestricted. Attach
folders with `--mount <name>=<path>` (read-only) or `--mount-rw`. Mount
providers are attached per invocation, so a later command without the flag sees
the mount fail closed.

`--model` selects the OpenAI model, `--instructions` sets persisted application
instructions, `--max-iterations` caps one turn, and `--timeout` bounds the wait
in seconds.

## Record and replay

`send --record <file>` saves every model response and HTTP port response of
the turn. `send --replay <file>` answers the same turn from that file with no
model, API key, or network, so a real-model session can run again offline:

```console
svit -i live send "Remember that the release color is blue." --record turn.json
svit -i again send "Remember that the release color is blue." --replay turn.json
```

A replay must start from the same process state and send the same message. A
model request whose conversation is not in the recording, or an HTTP request
with another method, URL, or body, fails the turn instead of guessing. The
`replayed` line reports whether every recorded response was used.

A recording identifies requests by digest and never stores request headers or
provider credentials. It does store responses in full, so treat it like any
other transcript of the session. The Rust API is `svit::Recorder` and
`svit::Replay`.

## Interrupted turns

A message committed by a `send` that was interrupted stays in the inbox. The
next `send` answers it first, then the new message, and prints both replies.

Two commands must not open the same instance at the same time.
