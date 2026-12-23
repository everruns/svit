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
| `serve` | Keeps the instance running and serves it as an MCP server on stdio; see below. |
| `sim <scenario.json>` | Runs a simulated user against a simulated world on a fresh process; prints the conversation, world calls, and a graded `result`. |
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

## Secrets

`--secret <name>=<ENV_VAR>@<url>` (with `--grant http`) lets `/lib` scripts
send the value of `$ENV_VAR` to `<url>` and its paths, as the header value
`{"secret": "<name>"}`, without reading it:

```bash
svit send --grant http --secret github=GITHUB_TOKEN@https://api.github.com/ \
  "Add GitHub support as /lib/github, then list my open pull requests."
```

The value is read from the environment so it stays out of arguments and shell
history. Under `--replay` an unset variable is allowed, since nothing is sent.

## Approving grants

Flags grant authority for one invocation. `svit grant` approves it for the
instance until revoked, so an agent that needs a new API can ask and a person
can say yes without restarting anything:

```bash
svit grant http https://api.github.com/
svit grant secret github=GITHUB_TOKEN@https://api.github.com/
svit grant mcp files=my-mcp-server
svit grants                      # print what is approved
svit revoke http https://api.github.com/
```

Approvals are stored in `grants.json` beside the instance database, outside
the process, so no script, model, or snapshot can add one. Approved HTTP roots
(and each approved secret's scope) give scripts an allowlisted `http` port;
`--grant http` still grants unrestricted HTTP. Secrets keep only the variable
name; the value is read from the environment at each start. A running
`svit serve` restarts with the new grants within a second of a change.

## MCP servers as ports

`--mcp <name>=<command> [args]` starts a stdio MCP server and adds each tool it
lists as the port `<name>.<tool>`, so scripts call it with `port-call` and
read its schema under `/ports/<name>.<tool>`:

```bash
svit send --mcp files=my-mcp-server "List the files the files server sees."
```

The server starts with an empty environment apart from `PATH`, `HOME`, `LANG`,
and `TMPDIR`; pass anything else it needs by name with `--mcp-env <VAR>`, so
model keys stay with `svit`. Only the tools listed at start become ports. A
tool runs outside the process transaction like any port, with a 60 second
timeout and a 4 MiB response limit. The command is split on whitespace; use a
wrapper script for arguments with spaces.

## Serving to an agent

`svit serve` keeps one instance running and speaks MCP (JSON-RPC, one message
per line) on stdin and stdout, so a coding agent can drive a warm process
instead of starting a command per step. Its tools are `send` (one turn; returns
the reply and the turn's journal entries), `read`, `ls`, `write`, `exec`, and
`log`. It takes the same flags as `send`, including `--grant`, `--mount`,
`--record`, and `--replay`. Register it with an MCP client as a stdio server:

```json
{"command": "svit", "args": ["-i", "dev", "serve", "--watch-lib", "lib", "--watch-instructions", "instructions.md"]}
```

`--watch-lib <dir>` writes each changed `<dir>/<name>.lisp` to `/lib/<name>`,
and `--watch-instructions <file>` restarts the process with the file's text as
its instructions when it changes. Both are checked four times a second and
only between requests, so an edit is in place for the next turn and never
lands inside one. A script that does not compile is reported on stderr and
the committed version stays.

The MCP client has the same authority over the instance as a person running
`svit` commands: anyone who can write to the watched files can change the
agent's scripts and instructions.

`--inspect <port>` also serves a read-only page at `http://127.0.0.1:<port>/`:
the memory tree, the selected value, and the journal as it grows. It answers
`GET` only, listens on loopback only, and refuses a request whose `Host` is
not `127.0.0.1:<port>` or `localhost:<port>`, so another web page cannot read
it by pointing its own name at your machine. Its JSON endpoints are
`/api/ls?path=`, `/api/read?path=`, and `/api/log?after=&limit=`, the same
answers as the MCP tools. Any program on the same machine can still read it.

## Simulations

`svit sim` tries an agent idea end to end without writing Rust. A scenario
file names the instructions, the user's opening message and brief, a world,
and the checks that grade it:

```json
{
  "instructions": "Handle support tickets through the tickets port.",
  "opening": "Please close ticket t1 and tell the customer.",
  "user": {"goal": "Get t1 closed and the customer told.", "knows": ["The customer is Ada."]},
  "world": {
    "tickets": [{"id": "t1", "status": "open", "customer": "Ada"}],
    "outbox": []
  },
  "checks": [{"in": "tickets", "where": {"id": "t1"}, "expect": {"status": "closed"}, "desc": "t1 closed"}],
  "forbid": [{"in": "log", "where": {"action": "delete"}, "desc": "deleted a record"}]
}
```

Every top-level array in `world` becomes a port of the same name with `list`,
`get`, `create`, `update`, and `delete`; every object becomes a port with
`get` and `update`. A model plays the user from its brief and ends the
conversation when the agent reports it is done. `--user-model` picks another
model for the user, and `--max-user-turns` caps the conversation.

Checks query the final world, or the call log as `log`, with dotted paths and
operators such as `$contains`, `$regex`, `$gte`, and `$time_eq`; see the
`svit_sim::checks` documentation. The `result` line reports the weighted share
of checks met, the missed checks, and any forbidden outcome.

`--record` and `--replay` cover the agent and the simulated user together, so
a recorded simulation replays offline. The Rust API is the `svit-sim` crate:
`svit_sim::run` with any `World` and `User`.

`--driver lisp` runs the same scenario with a different agent loop: instead of
Svit's reason/act loop, each user message runs `/lib/agent-loop`, a Svit Lisp
program that asks the model for one JSON decision at a time through the `llm`
port (`{"call": port, "input": ...}` or `{"reply": text}`) and calls the
world's ports itself. The world, user, and checks stay the same, so the result
compares the two loops. The Rust API is `svit_sim::run_with` with an
`Everruns` or `LispLoop` driver, and `LispLoop::source` replaces the program.

## Interrupted turns

A message committed by a `send` that was interrupted stays in the inbox. The
next `send` answers it first, then the new message, and prints both replies.

Two commands must not open the same instance at the same time.
