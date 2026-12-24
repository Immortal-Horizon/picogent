```
 ____ ____   __   ___    ____    ___  ____   ______ 
|    \    | /  ] /   \  /    |  /  _]|    \ |      |
|  o  )  | /  / |     ||   __| /  [_ |  _  ||      |
|   _/|  |/  /  |  O  ||  |  ||    _]|  |  ||_|  |_|
|  |  |  /   \_ |     ||  |_ ||   [_ |  |  |  |  |  
|  |  |  \     ||     ||     ||     ||  |  |  |  |  
|__| |____\____| \___/ |___,_||_____||__|__|  |__|  
                                                                                                                         
```

A small, fast, local coding agent written in Rust. Picogent runs in your
terminal, talks to the model provider you choose, edits files in the workspace
you point it at, and keeps a durable record of every session.

It is one binary with two client interfaces: an interactive terminal and
headless commands for scripts, CI and automation. In per-user mode, both
connect to a background daemon that owns the runtime and session event stream.
On Unix, an administrator can instead install the system daemon for users in
an allowed OS group. The service keeps separate state for each authenticated
UID and runs scheduled tasks without an attached terminal.

Picogent is also the first consumer of **neurust**, a set of Rust crates that
carry the agent engine, the built-in toolbox and the SQLite store.

The neurust SDK was split from picogent. You can use it to develop your own
agentic software today! See more at: neurust


## Contents

- [What Picogent is](#what-picogent-is)
- [Quick start](#quick-start)
- [The two front ends](#the-two-front-ends)
- [Command reference](#command-reference)
- [Scheduled tasks](#scheduled-tasks)
- [Unix service installation](#unix-service-installation)
- [Configuration](#configuration)
- [Providers and models](#providers-and-models)
- [Permissions](#permissions)
- [Tools](#tools)
- [Sessions and durability](#sessions-and-durability)
- [Skills, commands and agents](#skills-commands-and-agents)
- [MCP servers](#mcp-servers)
- [Using the terminal interface](#using-the-terminal-interface)
- [How it is put together](#how-it-is-put-together)
- [Building from source](#building-from-source)
- [Testing and CI](#testing-and-ci)
- [Project layout](#project-layout)
- [Design notes](#design-notes)
- [What this release guarantees](#what-this-release-guarantees)
- [What this release is not](#what-this-release-is-not)
- [Contributing](#contributing)
- [Troubleshooting](#troubleshooting)
- [Documents](#documents)
- [Licence](#licence)

## What Picogent is

Picogent is a local agent harness. In the default per-user mode, you run it as
your OS account and work in the workspace you select. An optional Unix system
daemon can serve multiple approved OS accounts over a local socket.

The product surface is deliberately small:

- **One binary.** `picogent` with no arguments opens the terminal interface.
  `picogent run "..."` is headless. There is no second program to install.
- **A workspace per session.** The `--directory` flag chooses the workspace.
  Sessions are grouped by project, and the project is derived from the
  workspace path.
- **Local identity boundaries.** The system daemon authenticates peers with
  OS credentials and separates databases, schedules and runtimes by UID.
  Provider credentials can use the user's config files or OS keyring; keyring
  access in system mode goes through a per-user credential broker.
- **One durable record.** Every session is an append-only event log projected
  into SQLite. The transcript, token usage and replay views are all derived
  from that log.

## Quick start

### 1. Install

From a checkout of this repository:

```sh
cargo install --path crates/picogent
```

Or build a release binary and run it from `target/release`:

```sh
cargo build --workspace --release
./target/release/picogent --version
```

The release build is a single self-contained executable. TLS is `rustls`, so
there is no OpenSSL to install and no system TLS stack to agree with.

### 2. Set a provider key

Picogent reads the usual provider environment variables:

```sh
export ANTHROPIC_API_KEY="..."
export OPENAI_API_KEY="..."
export GEMINI_API_KEY="..."
```

You only need the key for the provider you intend to use.

### 3. Choose a model

The simplest path is to set a model in `picogent.toml`:

```toml
model = "anthropic/claude-sonnet-4-6"
```

A model reference has the shape `provider/model` and may carry a variant after
`#`, for example `openai/gpt-5#high`. If no model is configured, Picogent
falls back to a provider that has a key available; if none does, it says so
plainly instead of guessing.

### 4. Run

Interactive:

```sh
picogent
```

Headless:

```sh
picogent run "add a healthcheck endpoint and test it"
```

Continue the most recent session:

```sh
picogent run --continue "now update the README"
```

Machine-readable output:

```sh
picogent run --format json "summarise the last commit"
```

## The two front ends

The terminal interface runs under `Mode::Prompt`: a person is there, so it can
ask permission and ask questions. A headless run denies permission requests by
default, because nobody is there to answer them. `--auto` accepts requests
automatically; `--yolo` skips permission handling entirely.

## Command reference

Run `picogent --help` for the full list, or `picogent <command> --help` for one
command's flags. The global `--directory` option chooses the workspace and is
accepted by every command.

| Command | What it does |
|---|---|
| `picogent` | Open the terminal interface. |
| `picogent tui` | Open the terminal interface explicitly. |
| `picogent acp` | Serve the Agent Client Protocol over stdio for editor integrations. |
| `picogent run [PROMPT]` | Run one session headlessly. |
| `picogent sessions` | List recent sessions for this project. |
| `picogent search <TEXT>` | Search message text and tool output across this project's sessions. |
| `picogent session <ID>` | Print one session's transcript. |
| `picogent export <ID>` | Export a session transcript as Markdown or JSON to stdout; use `--output <PATH>` to save it. |
| `picogent share <ID>` | Write a local HTML sharing artifact; use `--format json`, `--output <PATH>`, or `--no-redact` to change the output. |
| `picogent voice models` | Review curated local speech models, their sizes, and license notes. |
| `picogent voice setup` | Download curated models or register manually installed speech model paths. |
| `picogent voice status` | Check local inference build support and configured model files; add `--format json` for structured output. |
| `picogent replay <ID>` | Print the durable event log. |
| `picogent fork <ID>` | Copy a session at a message boundary. |
| `picogent revert <ID>` | Truncate a transcript from a message. |
| `picogent undo <ID>` | Take back the last revert. |
| `picogent rename <ID> <TITLE>` | Rename a session. |
| `picogent stats` | Show token and cost usage. |
| `picogent tasks <ID>` | List the subagent sessions a session delegated to. |
| `picogent agent` | List agents, or show one as JSON. |
| `picogent config` | Show or update configuration. |
| `picogent version` | Print the version. |

### `picogent acp`

Configure an ACP-compatible editor to start `picogent acp` as its agent process.
Picogent creates and runs sessions through the per-user daemon, streams assistant
text back to the editor, forwards cancellation, and sends daemon permission
prompts to the editor for a response. The daemon remains the owner of session
state and tool execution.

The ACP adapter accepts the requested workspace root, text and resource-link
prompt blocks, daemon permission prompts, and form-based question elicitation
when the editor advertises that capability. Image prompt blocks are stored as
durable attachments and passed to image-capable providers; invalid or oversized
payloads are rejected. Questions are cancelled with a notice for clients that
do not support forms. Editors can load daemon-owned sessions and replay up to
1,000 messages, including tool calls;
larger transcripts are rejected instead of silently truncated. Tool starts,
results, and bounded output are also streamed during prompts. Additional
workspace roots, client-provided MCP servers, and custom system prompts are not
supported yet; configure workspace policy and MCP through
Picogent before connecting an editor.

### `picogent run`

```
picogent run [OPTIONS] [MESSAGE]...

  -s, --session <ID>       Resume a session by id
  -c, --continue           Continue from the latest session
      --model <REF>        Model reference: provider/model#variant
      --agent <ID>         Agent id: build, plan, general, or a custom one
      --format <FORMAT>    default, json, or silent
      --auto               Auto-approve permission requests
      --yolo               Skip permission checks
```

The prompt is the joined message arguments. A leading `/name` is expanded as a
user-defined command before the prompt is built, so a headless run gets the
same commands a terminal session does. If the command names an agent or a
model, the session switches to it before the turn starts.

`--format json` emits newline-delimited JSON events while the turn runs, then a
final JSON object containing the session and its messages. `--format silent`
suppresses the human transcript but still runs the turn.

### Session operations

`fork` copies a session up to and including a message, or the whole session
when `--at` is omitted. The new session id is printed on stdout, so it can be
captured by a script.

`revert` removes a message and everything after it. Omitting `--from` empties
the transcript. A revert is undoable until something else is sent to the
session, and `undo` says exactly that when the window has closed.

`tasks` exists because subagent sessions are hidden from `sessions`: a
delegation you cannot inspect is a delegation you have to trust.

## Scheduled tasks

The daemon can run prompts on a cron schedule after the terminal closes. Each
OS user has a separate `~/.config/picogent/tasks.toml` file (on Windows, under
`%APPDATA%\picogent`). Editing the file does not change the active schedule;
run `picogent schedule reload` to validate and activate a new generation.
`enabled = true` approves the task and its current tool grants for that reload.
Removing or disabling a task cancels its queued runs.

Every unattended task uses an explicit deny-by-default policy. Each tool grant
names resource patterns and must set memory and process ceilings. Network
destinations belong to the individual tool grant, so allowing one tool to reach
a host does not grant that host to another tool.

```toml
[[tasks]]
id = "weekday-review"
enabled = true
workspace = "/home/alex/project"
prompt = "Review the changes and summarize actionable findings."
session = "new_per_run"
overlap = "skip"
timeout_seconds = 1800
sandbox = "strong"

[tasks.schedule]
cron = "0 9 * * 1-5"
timezone = "Europe/Berlin"

[tasks.policy]
default = "deny"
network_default = "deny"

[[tasks.policy.tools]]
name = "read"
resources = ["src/**"]
memory_bytes = 16777216
process_count = 1

[[tasks.policy.tools]]
name = "webfetch"
resources = ["https://docs.example.com/**"]
memory_bytes = 268435456
process_count = 1

[[tasks.policy.tools.egress]]
host = "docs.example.com"
ports = [443]

[tasks.misfire]
policy = "skip"
grace_seconds = 3600
overdue = "within_grace"
```

`resources` scopes each grant to tool resources such as workspace paths or
URLs. `egress` is optional and scoped to that tool. Resource ceilings are
required because scheduled runs have no UI to ask for permission. The system
administrator's security policy can further restrict tools, destinations and
resource maxima; unsupported or unverified sandbox controls make a run fail
closed.

`[tasks.misfire]` controls what happens when the daemon wakes after a scheduled
time. With `policy = "skip"`, `overdue = "all"` discards every due occurrence
after a delayed wake, while `overdue = "within_grace"` runs each occurrence
still inside `grace_seconds` and skips older ones. The latter can create a
burst after downtime. `policy = "run_once"` coalesces missed times into one
run at the latest occurrence still inside the grace window. The grace limit is
seven days.

Check the active generation and any reload errors with `picogent schedule
status`. Schedules and runs remain owned by the daemon, so they continue when
all attached terminals close. If provider credentials use the OS keyring, its
per-user credential service must be available and the keyring unlocked;
scheduled runs fail closed when credentials cannot be retrieved.

## Unix service installation

The normal per-user daemon starts on the first Picogent command and stays up
until `picogent daemon-stop`. No service installation is needed for that mode.

On Unix, Picogent clients use automatic endpoint discovery by default. They
prefer the system daemon when its socket accepts a connection, then use the
per-user daemon only when the system endpoint is absent or refuses connection.
The chosen endpoint remains fixed for a workspace client and its attached
session handles, including streams, reconnects and transcript reads. Protocol,
authorization and daemon failures
are reported without switching storage. Set `PICOGENT_DAEMON_ENDPOINT=user`
or `system` to select one explicitly; `auto` restores discovery. A system
selection never starts a private daemon when the system service is unavailable.
If automatic discovery finds no daemon, the per-user daemon started by the
first command is pinned before startup returns. Authorization and protocol
failures do not trigger a private-daemon fallback.
Windows currently supports the per-user named pipe only.

Daemon shutdown stops new accepts first, signals schedulers, drains tracked RPC
connections for up to five seconds, and gives scheduler tasks up to ten seconds
to stop active runs and record their outcomes. The scheduler supervisor now
waits for that cleanup after broadcasting shutdown; it aborts a scheduler only
when the same deadline expires. Remaining tasks are then aborted before
workspace runtimes are stopped. Workspace and sandbox-service shutdown share a thirty-second
deadline per user host, with ten-second limits for each shutdown stage; a timed
out runtime is logged and sandbox cleanup is still attempted while time remains.
The system daemon stops user hosts concurrently under one shared thirty-second
deadline rather than multiplying the limit by the number of users.
The owned socket is removed after an inode check. Durable scheduler leases
remain the recovery authority when an occurrence cannot save a terminal result
before the daemon exits.

The daemon remains a modular monolith in one process. Its listener owns peer
authentication and process shutdown; the system daemon resolves a peer UID to a
single-flight `UserHost` containing that user's store, policies, scheduler
snapshot, credential broker, and workspace registry. Each `WorkspaceHost` owns
its canonical path, event bus, cached configuration snapshot, and single-flight
runtime cell. The workspace registry owns revocation state and per-path
lifecycle gates, so one workspace's teardown does not block another workspace.
Configuration reload holds the same workspace read gate through the full
asynchronous apply, so revocation cannot remove the host midway through a
reload. The runtime also
owns extension-hook observers and stale MCP cleanup tasks in a bounded `JoinSet`;
shutdown stops the observer, drains those tasks, then closes the session manager
and sandbox services. Workspace revocation attempts every teardown stage under a
shared deadline; if cleanup fails, access remains revoked and the host is retained
so an explicit restore can retry cleanup before replacing it. A runtime that has
entered shutdown rejects later reloads.

The crate boundary is a clean dependency split. `picogent-protocol` owns the
versioned JSON envelopes, shared session, coding-task, and checkpoint payloads,
frame codec, and size checks.
`picogent-client` owns endpoint-pinned IPC, typed request construction, stream
reconnection, and RPC operations; it depends on the protocol crate but not the
engine, store, or sandbox crates. `picogent-engine` imports those wire types
directly and owns server dispatch and execution. There is no engine re-export
facade for client types. `picogent-app-client` holds typed application
operations and session artifact helpers, while the executable owns CLI parsing,
presentation, and daemon command selection.
`picogent-config` owns identity and path construction, layered configuration,
extension bundles, prompt layers, credential-backend settings, and sandbox
policy definitions. The daemon imports these product-level values and enforces
them; clients use the same crate without depending on runtime or storage code.
MCP destination syntax validation lives there too, while live resolution and
egress enforcement remain in the engine.

This boundary is a clean break: the client SDK has no engine-backed feature,
daemon re-export module, or compatibility API for callers that used to depend
on engine internals. Frontends use the client and product-specific app-client
APIs; daemon-only runtime operations remain in the engine.

RPC framing and operation dispatch live under `daemon/rpc/`; session admission,
interaction, inspection, and mutation operations are grouped in
`daemon/session_operations.rs`. Workspace model, agent, MCP, LSP, and
prompt-layer operations are grouped in `daemon/workspace_operations.rs` instead
of the daemon entry module. Snapshot activation, workspace edits, and credential
backend operations live in `daemon/config_operations.rs`. Engines still run as
Tokio tasks in the daemon; worker processes and platform sandbox backends remain
the OS isolation boundary. A Tokio task panic does not inherently crash the
process, and the supervisor restarts scheduler tasks, but per-user engine tasks
do not protect other users from process aborts, out-of-memory termination, or
other process-wide failures. We keep this in-process model for now: a per-user
engine process would add another IPC protocol and duplicate runtime memory, while
the durable per-user stores and scheduler leases already define restart recovery
at the daemon boundary. Revisit process-level engine isolation if production
evidence shows cross-user impact from engine failures or if credential and OS
privilege separation requires each user's engine to run under that user's
identity.

Each user host runs its own durable scheduler component. It records deterministic
occurrences and advances schedule cursors transactionally, then claims queued
runs under renewable, fenced leases. System-daemon user schedulers share the
administrator's process-wide concurrency cap. Scheduling and execution now have
separate modules: the scheduler claims occurrences, while the execution routine
resolves the task's runtime and applies its persisted policy. Headless runs,
interactive prompt RPC, and scheduled runs share `RunService` for session
resolution, prompt admission, policy installation, interruption, and durable
terminal-event reconciliation. Live broadcasts keep output responsive; the
event log is checked so a dropped terminal broadcast does not strand a run.
RPC stream writes have a five-second bound: a stalled or disconnected run
client is detached while the daemon continues the admitted execution and
checks its durable terminal state. When a `session.follow` transport drops, the
client reconnects to the same selected daemon and resumes after its last durable
event sequence; application errors and replay gaps return to the frontend. A
broadcast gap is reported explicitly and requires replay from that cursor.
When a scheduled worker loses its lease, the daemon interrupts it before
releasing the occurrence. A confirmed stop permits recovery; an unconfirmed
stop is recorded as `OutcomeUnknown` so the scheduler cannot automatically
repeat possible external effects.
The daemon supervisor restarts a scheduler that panics or exits unexpectedly
with bounded backoff, and waits for its shutdown cleanup before cancelling and
reaping a child that exceeds the coordinated shutdown deadline.
The daemon's `session.run` handler enters this service directly; it does not
invoke the CLI command implementation. The CLI keeps recovery notices and
terminal rendering in its frontend layer. If a scheduled prompt was durably
delivered before a crash, recovery uses only a later durable terminal event;
when event and delivery timestamps collide at millisecond precision, the run
remains `OutcomeUnknown` so an earlier occurrence cannot be mistaken for the
current result. Schedule status and reload use the engine-independent
`UserClient`; the executable reads the caller's bounded `tasks.toml` and sends
that snapshot over the selected IPC endpoint, where the daemon validates it
before comparing or activating a generation. `UiRuntime` pins one typed client to
the endpoint selected at startup; TUI session listing and creation, prompts,
transcript reads, event following, interruption, interaction replies, inbox and
revert state, delegations, shell jobs, mutations, session policy, task lists,
coding plans, shell egress, prompt overlays, command expansion, tool preflight,
checks, transcript reads for local export/share rendering, checkpoints, workspace
reload, agent discovery, prompt-layer reports, session search, workspace
configuration edits, MCP/LSP status and control, model discovery, and usage
reports use that client. Export and share render local artifacts from a
client-fetched transcript; they are not daemon RPC operations. Configuration
edits remain on the client side and are activated by sending the resulting
validated snapshot over the selected IPC connection. `UiRuntime` is owned by
`picogent-tui`, where frontend configuration,
settings, skills, commands, and model-catalog presentation state belong; the SDK
owns transport and client operations.
ACP retains a client per protocol session and routes prompt, follow, mode,
permission, question, and basic session lifecycle operations through the typed
API. `picogent-client` contains only IPC/protocol and serialization dependencies.
The `picogent-acp` crate uses the engine-independent `WorkspaceRpcClient`; the
executable supplies the validated configuration snapshot provider and pinned
daemon endpoint. Its dependency graph does not include `picogent-engine`. The
CLI's configuration read, edit, and reload commands also use the typed workspace
client while keeping output rendering in the executable. MCP
status, reconnect, and configuration commands use that same pinned client;
provider configuration, health, and credential updates do too. Interactive
OAuth remains in its specialized CLI flow, with daemon ownership checks and
configuration activation sent through the same pinned workspace client before
credential mutations. Model discovery and refresh also use
the pinned workspace client, as do agent-profile listing and changes and
workspace revoke/restore operations. Voice configuration and ChatGPT background
usage settings use the same client path. Headless run/review operations reuse
the endpoint policy selected by the executable, and project manifest and
instruction-draft requests go through the pinned workspace client. Credential
backend status, validation, and migration use the workspace client so backend
selection and keyring writes stay bound to that endpoint. Doctor checks and TUI
project-manifest inspection also use the typed client API, keeping diagnostic
and workspace requests out of the daemon implementation module. Daemon status
and shutdown now use the client crate's selected-endpoint health and shutdown
operations, with presentation and sandbox capability notices owned by the CLI
frontend; daemon launch remains executable-specific.
Headless retries keep the selected daemon and submission ID fixed, and retry
only transport failures. The daemon verifies that a retried submission ID is
still bound to the same session and prompt payload; conflicting reuse is
rejected. Shell-backed slash-command expansion records a durable
preflight marker before running; completed output is reused for a retry, while
an interrupted preflight remains uncertain and is never repeated automatically.
Preflight ownership is keyed by the per-user database and submission ID, then
bound to the first session, so another workspace cannot repeat a shell effect
by presenting the same ID.
Unix and Windows daemon listeners both register connection and scheduler tasks
with the supervisor and drain them before workspace services are stopped.

Runtime acquisition and task-specific timeout and recovery decisions remain in
the daemon execution routine, and ACP reaches execution through the daemon RPC
service. The `UserHost` implementation and registry live in
`daemon/user_host.rs`; request validation,
operation dispatch, and streaming handlers live under `daemon/rpc/`. The RPC
root handles framing and connection-level validation; session dispatch and the
`session.run`/`session.follow` streams live in `daemon/rpc/session.rs`, workspace
and project operations live in `daemon/rpc/workspace.rs`, and health, scheduler
control, and credential operations live in `daemon/rpc/control.rs`. Listener
startup, endpoint and lock ownership, peer admission, and coordinated process
shutdown live in `daemon/supervisor.rs`; connection-level peer verification
remains in `daemon.rs`. The per-user keyring helper service and its wire client
live in `credential_broker.rs`. `picogent-client` has no dependency on the
engine, database, or sandbox backends. The ACP and headless CLI use its
engine-independent RPC layer with stable submission IDs and replay filtering
across reconnects. Picogent-specific typed workspace and session operations
shared by the CLI and TUI live in `picogent-app-client`, which builds local
config snapshots on top of the injected IPC client. Frontend rendering remains
in `picogent-tui` and the executable. Session listings and delegation results
use protocol-owned DTOs. `WorkspaceRpcClient` and `SessionRpcClient` return
protocol summaries directly; embedders supply endpoint discovery and validated
configuration snapshots.

### Engine process isolation assessment

System-daemon user hosts currently share one address space. Separate stores and
peer-UID checks prevent ordinary cross-user request routing, but they do not
contain an engine panic, memory corruption, or a compromised engine component
from affecting the supervisor and other users. Sandbox workers still provide
their own operating-system isolation for tool execution.

If stronger failure isolation becomes necessary, a supervised engine process
per OS user is the smallest useful next boundary: the supervisor can restart one
user's engine without losing other hosts. A child running as the service account
would improve crash containment but would not provide OS-identity separation or
make another user's credentials inaccessible by itself. Stronger credential
separation would need a user-owned process identity or a strictly scoped
per-user credential broker channel. The process boundary also adds private IPC,
worker cleanup, restart recovery, and memory overhead; the existing per-UID
database can remain in place. A process per workspace would further limit
workspace failures, but would duplicate provider, MCP, and runtime state and is
not justified by the current failure model. Picogent therefore keeps execution
in-process for now and should first stabilize the `UserHost`/`WorkspaceHost`
ownership seams and recovery contracts.

### Linux multi-user daemon

The supplied system unit runs as the unprivileged `picogent` account. Create
that account and its `picogent` group once, then install the administrator
config and unit from the repository. On systems with the standard shadow
utilities:

```sh
sudo groupadd --system picogent
sudo useradd --system --gid picogent --home-dir /var/lib/picogent \
  --shell /usr/sbin/nologin picogent
sudo install -d -o root -g root -m 0755 /usr/local/etc/picogent
sudo install -o root -g root -m 0644 packaging/linux/daemon.toml \
  /usr/local/etc/picogent/daemon.toml
sudo install -o root -g root -m 0644 packaging/linux/picogent.service \
  /etc/systemd/system/picogent.service
sudo systemctl daemon-reload
sudo systemctl enable --now picogent.service
```

The sample `daemon.toml` allows the `picogent` group, which must match the
unit's `Group=`. Add client accounts to that group and have them start a new
login session so the supplementary group applies. Change both files together
if you choose a different group. The unit creates `/run/picogent` and
`/var/lib/picogent`; the daemon keeps each user's database and scheduled tasks
in a separate UID directory.

The system daemon is not root and has no automatic access to private workspaces.
Grant its service account ACL access only to workspaces it must serve, including
the required access to existing files and newly created files. Before removing
that access, run `picogent workspace revoke` from an attached client; the daemon
stops that workspace's workers and fences it until access is restored. The
FreeBSD RC script and matching `daemon.toml` are under `packaging/freebsd/`.

### FreeBSD multi-user daemon

The RC service runs Picogent as the unprivileged `picogent` account. Create the
service and client groups and account once, install the root-owned config and
RC script, then enable the service:

```sh
sudo pw groupadd picogent
sudo pw groupadd picogent-clients
sudo pw useradd picogent -g picogent -d /var/db/picogent \
  -s /usr/sbin/nologin -m
sudo install -d -o root -g wheel -m 0755 /usr/local/etc/picogent
sudo install -o root -g wheel -m 0644 packaging/freebsd/daemon.toml \
  /usr/local/etc/picogent/daemon.toml
sudo install -o root -g wheel -m 0555 packaging/freebsd/rc.d/picogent \
  /usr/local/etc/rc.d/picogent
sudo sysrc picogent_enable=YES picogent_clients_group=picogent-clients
sudo service picogent start
```

Add each client with `pw groupmod picogent-clients -m <user>`. The configured
`allowed_group` in `daemon.toml` must match `picogent_clients_group` in RC
configuration. Grant the service account ACL access only to workspaces it must
serve, and use `picogent workspace revoke` before removing that access. The
daemon does not need jail-management privilege; its worker filesystem boundary
uses Capsicum, with the platform limits described above.

The Linux keyring broker is a separate systemd **user** service. Install the
unit for each account that uses keyring credentials, then enable it from that
account's logged-in systemd user session:

```sh
mkdir -p ~/.config/systemd/user
install -m 0644 packaging/linux/picogent-credential-broker.service \
  ~/.config/systemd/user/picogent-credential-broker.service
systemctl --user daemon-reload
systemctl --user enable --now picogent-credential-broker.service
```

The unit expects Picogent at `/usr/bin/picogent`; update `ExecStart` if it is
installed elsewhere. The broker needs the user's keyring service and an
unlocked keyring. Scheduled runs fail closed while the broker is unavailable
or the keyring is locked.

## Configuration

Picogent reads TOML configuration. Files are merged from lowest to
highest precedence:

1. The global configuration directory.
2. Each ancestor of the workspace, from the root down.
3. The workspace itself.

The global directory is `~/.config/picogent` on Unix and
`%APPDATA%\picogent` on Windows. The project's own dot-directory,
`.picogent/`, is searched before the project root.

The file name is `picogent.toml`. The repository's
[`picogent.toml`](./picogent.toml) contains its safe project defaults; a smaller
file is usually enough:

```toml
model = "anthropic/claude-sonnet-4-6"
small_model = "openai/gpt-3.5-turbo"
default_agent = "build"
formatter = true

[[permissions.rules]]
action = "read"
resource = "*"
effect = "allow"

[[permissions.rules]]
action = "shell"
resource = "cargo *"
effect = "allow"

[limits]
max_steps = 100
compaction_threshold = 0.8
```

`picogent config` prints the global configuration file and can update it:

```sh
picogent config
picogent config --model anthropic/claude-sonnet-4-6
picogent config --agent plan
```

Unknown keys are reported rather than ignored. A key that was removed before
1.0.0 gets a different message from a key that never existed, because "this
was removed" and "this is a typo" send the reader to different places.
Config edits write normalized TOML, so comments and original formatting are not
preserved.

### Environment variables

| Variable | Meaning |
|---|---|
| `PICOGENT_HOME` | Home directory used for path resolution. |
| `PICOGENT_CONFIG` | Configuration directory. |
| `PICOGENT_DATA` | Data directory, including the database. |
| `PICOGENT_STATE` | State directory. |
| `PICOGENT_CACHE` | Cache directory. |
| `PICOGENT_DB` | Explicit database file path. |
| `PICOGENT_LOG` | `tracing` filter for diagnostics on stderr. |

Diagnostics never go to stdout. Stdout is reserved for command output, which is
what makes `--format json` safe to pipe.

### Configuration keys

The top-level keys are:

`$schema`, `model`, `small_model`, `default_agent`, `default_subagent`, `username`,
`instructions`, `disabled_providers`, `shell`, `formatter`, `websearch`,
`sandbox`, `provider`, `agent`, `permissions`, `limits`, `retry`, `mcp`,
`extensions`, `experimental`.

The nested sections with stable keys are `shell`, `sandbox`, `limits` and
`retry`. Host-specific settings live under `[extensions.<host>]`; Picogent's
terminal preferences use `[extensions.picogent.tui]`. Neurust preserves host
tables without assigning product-specific meaning to their contents.
`default_subagent` selects the configured subagent used when a task call omits
`subagent_type`; Picogent defaults it to `general`.

Move any former top-level `theme` and `[tui]` values into
`[extensions.picogent.tui]` when updating an existing configuration.

Choose a TUI palette with `extensions.picogent.tui.theme`:
`dark`, `light`, `ayu-dark`, `ayu-mirage`, `ayu-light`, `gruvbox-dark`,
`gruvbox-light`, `nord`, `solarized-dark`, or `solarized-light`. Short family
names such as `ayu` and `gruvbox` select their dark variants. A non-`auto`
`extensions.picogent.tui.theme_mode` takes precedence; the interactive settings
editor writes the selected palette there. Set
`extensions.picogent.tui.thinking_expanded` to start reasoning blocks open. For
example:

```toml
[extensions.picogent.tui]
theme_mode = "gruvbox-dark"
thinking_expanded = true
```

### Security ceilings

On Unix, an administrator can set global ceilings in
`/usr/local/etc/picogent/picogent.toml` under `[security]`. The per-user global
config can only make those ceilings tighter, using
`[extensions.picogent.security]`:

```toml
[extensions.picogent.security]
allowed_tools = ["read", "glob", "grep"]
max_memory_bytes = 536870912
max_process_count = 4
minimum_sandbox = "strong"

[[extensions.picogent.security.egress.webfetch]]
host = "docs.example.com"
ports = [443]
```

Tool and egress lists intersect with the administrator's lists. Resource
values use the lower ceiling, and `minimum_sandbox = "strong"` requires the
verified strong profile. An empty allowlist denies that capability. These
user restrictions belong in the global user config; project config cannot
change them. The administrator-only top-level `[security]` table is rejected
from client-supplied config.

## Providers and models

Picogent speaks several provider dialects:

- Anthropic Messages.
- OpenAI Chat Completions and the OpenAI Responses API.
- OpenAI-compatible endpoints.
- Google Gemini.

Provider selection is per message, not per session. A session can start on one
model and switch with `/model` or `--model`, and the transcript records which
model produced each message.

Provider entries can be configured explicitly:

```toml
disabled_providers = []

[provider.anthropic]
api_key = "${ANTHROPIC_API_KEY}"
timeout_ms = 60000
```

The model catalog is an embedded snapshot of models.dev, so model resolution,
context limits and pricing work without a network call. The snapshot can be
refreshed from models.dev at runtime.

Prompt caching is applied where the provider supports it. The system prompt is
split into a stable half and a volatile half, and cache breakpoints are placed
on the parts that are worth reusing. Other dialects ignore cache markers they
do not understand.

## Permissions

Every tool call, and every access outside the workspace, is checked against an
ordered ruleset. A rule has three parts:

```toml
[[permissions.rules]]
action = "write"
resource = "src/**"
effect = "allow"
```

- `action` names the operation: `read`, `write`, `edit`, `shell`,
  `external_directory`, or a tool name.
- `resource` is matched with wildcards.
- `effect` is `allow`, `deny` or `ask`.

Rules are evaluated in order and later rules win. Per-agent rules are layered
on top of the global rules, so the `plan` agent can deny edits without
changing what the `build` agent may do.

There are four permission modes:

| Mode | Used by | Behaviour |
|---|---|---|
| `Prompt` | Terminal interface | Ask the user for every `ask` decision. |
| `AutoAccept` | `run --auto` | Answer every request with `once`. |
| `DenyAll` | Headless default | Reject every request. |
| `Bypass` | `run --yolo` | Skip permission handling entirely. |

A headless run defaults to `DenyAll` because a turn parked on a prompt nobody
will read is a hang, not a safety feature. `--auto` is the usual choice for
trusted automation; `--yolo` is for disposable workspaces.

An `always` reply persists the rule for the project. Saved permissions are
stored in SQLite and can be revoked by removing them from the database or by
changing the configuration.

Shell rules get one extra check: a broad `allow` does not cover a command line
that shells out with a pipe, redirection, `;`, `&&`, `||`, a backtick or `$(`.
Such a line is downgraded to `ask` unless a rule names the whole line exactly.
A rule that says `git *` is a rule about `git`, not about everything a shell
can do after it.

### Process isolation and platform limits

Out-of-process tools require a verified operating-system sandbox. Picogent
does not fall back to an unsandboxed worker when the selected backend is
unavailable.

| Platform | Available profile |
|---|---|
| Linux | Bubblewrap workers use delegated cgroup v2 memory and process limits. Network access goes through the daemon broker. Calls fail closed if required controls are unavailable. |
| FreeBSD | Capsicum confines built-in filesystem workers to workspace descriptors. It cannot block worker-created network sockets or enforce per-worker process-count limits. Scheduled tasks have no egress. |
| OpenBSD | `pledge()` and `unveil()` confine built-in filesystem workers and deny network and process creation. Memory limits apply per process. Scheduled tasks require `process_count = 1`. |
| Windows | Built-in file tools use brokered `WorkspaceFs`; `webfetch` and `websearch` use brokered egress. Interactive shell uses a degraded AppContainer profile. |

The Windows shell profile requires registering Picogent's AppContainer identity
and granting its SID access only to the intended workspace. The shell uses
direct workspace ACL access, so it can read or change workspace secrets and
does not enforce workspace path limits through `WorkspaceFs`. It may also
access other resources whose ACL grants `ALL APPLICATION PACKAGES`. Shell
networking and background jobs are disabled. PowerShell may not use the
workspace as its relative working directory; use absolute paths. The browser
tool is an unavailable stub. On platforms without a verified backend, tools
that require OS sandboxing fail closed.

## Tools

Picogent's built-in toolbox and sandbox worker runtime live in the separate
`picogent-tools` crate. Neurust remains tool-protocol-only; its small
`neurust-tools` crate is an SDK example and is not a Picogent dependency.

| Tool | What it does |
|---|---|
| `read` | Read a file, with line numbers and BOM handling. |
| `write` | Create or replace a file. |
| `edit` | Replace an exact string in a file. |
| `patch` | Apply a file-oriented diff, resolving every hunk before writing. |
| `glob` | Find files by pattern. |
| `grep` | Search file contents. |
| `shell` | Run a command in the workspace. |
| `webfetch` | Fetch a URL and return readable text. |
| `sandbox` | Run code in a container with real containment. |
| `websearch` | Query a configured SearXNG instance. |
| `skill` | Load a skill's instructions on demand. |
| `question` | Ask the user a question and wait for an answer. |
| `task` | Delegate a bounded task to a subagent session. |

Two of these deserve a note.

`patch` resolves every hunk before it writes anything. A patch whose third file
has a bad context leaves the first two untouched, because a half-applied patch
leaves the model reasoning about a repository state it cannot see.

`sandbox` refuses to run code locally. It requires a container runtime and
reports the containment it actually got. No network unless asked, a read-only
root filesystem, dropped capabilities, and memory, CPU and PID ceilings.

### Formatter after writes

`formatter = true` runs the project's own formatter after `write`, `edit` and
`patch`, then re-reads the result so the model is told what actually landed.
It is off by default because a feature that rewrites your files should be
something you turn on. A map configures formatters by name, and `command`
replaces the built-in detection for an unusual toolchain.

### Large output

When tool output is too large to send, it is written to a file under the data
directory and the model is told the path. The part that matters survives
instead of being truncated from the end. Spilled files are retained for seven
days.

## Sessions and durability

A session is a durable, ordered event log. The transcript and the usage views
are projections of that log, written in the same transaction as the fact they
describe, so a read model can never disagree with the log.

```
   prompt
     |
     v
  +--------+     +----------------+     +------------------+
  | inbox  |---->|  turn runner   |---->|   event log      |
  +--------+     | steps, tools,  |     | append-only      |
                 | provider calls |     +---------+--------+
                 +----------------+               |
                                                  v
                                       +---------------------+
                                       | projection (SQLite) |
                                       | messages, parts,    |
                                       | usage, permissions  |
                                       +---------------------+
```

What this buys you:

- **Crash recovery.** A session interrupted mid-turn is reopened at startup.
  The interrupted model call is not replayed, because that request was never
  recorded, and the recovery text says so.
- **Replay.** `picogent replay <id>` prints the log itself, not the projected
  transcript. What the log holds is what a restart would reconstruct.
- **Fork and revert.** Both operate on message boundaries in the log, so the
  result is a real session, not a copied text file.
- **Auditability.** Every step, tool call, token count and cost is recorded.

The SQLite schema version is an integer that counts migrations. It is not the
crate version, and the two are deliberately unrelated: a release can happen
without a migration, and a migration can be appended without a major release.

## Skills, commands and agents

Agents, commands and skills are Markdown files with frontmatter. Commands and
skills are discovered from the workspace and its ancestors; agents are also
discovered from the configuration directories. Commands and skills are
re-read by `/reload`; agents are resolved when a session needs them.

### Skills

A skill is a directory containing `SKILL.md` (or `skill.md` or `index.md`).
Skills are discovered in:

- `skills/` in the workspace.
- `.picogent/skills/` in the workspace.
- The same paths in ancestors of the workspace.

Picogent presents a skill catalog and loads a skill's instructions only when
the model requests it or the user names it with `@name`. Keeping unrelated
skill text out of each request is the point.

### Commands

A command is a prompt you write once and invoke by name. A file at
`commands/release.md` becomes `/release`; `commands/deploy/prod.md` becomes
`/deploy/prod`. Commands may set `description`, `agent`, `model` and
`subagent` in frontmatter.

Substitution supports `$1` through `$9`, `$ARGUMENTS`, and shell substitution
with a backtick command. If a template uses no placeholder, the arguments are
appended after a blank line rather than discarded.

### Agents

The built-in agents are `build`, `plan` and `general`. `build` is the default
coding agent. `plan` is read-only: it may inspect the codebase and produce a
plan, but it must not create, modify or delete files. `general` is a
general-purpose agent.

Custom agents are Markdown files under `agent/`, `agents/`, `mode/` or
`modes/` in the configuration directories, or entries in the `agent` section
of the configuration. An agent can set its model, prompt, step budget,
temperature, reasoning effort, tool allow-list and permission rules.

`picogent agent` lists them; `picogent agent build` prints one as JSON.

### Instruction files

`AGENTS.md`, `PICOGENT.md`, and `CLAUDE.md` are discovered at the workspace
root, in that order, plus configured instruction references allowed by the
active policy. Their contents are part of the system prompt.

## MCP servers

Model Context Protocol servers can contribute tools. A server is configured
under `mcp`. Servers are disabled unless `enabled = true` is set explicitly;
reload starts only entries with that setting:

```toml
[mcp.example]
enabled = true
type = "stdio"
command = ["example-mcp-server"]
timeout_ms = 5000

[mcp.example.environment]
TOKEN = "${EXAMPLE_TOKEN}"

[mcp.remote]
enabled = true
type = "http"
server_url = "https://example.com/mcp"

[mcp.remote.headers]
Authorization = "Bearer ${TOKEN}"
```

A server that fails to start is reported before any turn begins, and again by
`/mcp`. It is not fatal, but it is never silent: a capability the model can see
must not be one that quietly does nothing. `/reload` reconnects servers and
applies the result as registry edits, so an MCP server that failed at startup
can be fixed without restarting Picogent.

Servers that advertise MCP resources or prompts also expose `resources_list`,
`resource_read`, `prompts_list`, and `prompt_get` as separate model-callable
operations. Each operation uses the normal permission prompt; reads are scoped
to the requested resource URI or prompt name (`mcp:resource:<uri>` and
`mcp:prompt:<name>`). Listing uses `mcp:resources:list` or `mcp:prompts:list`.
Scheduled tasks must grant each operation explicitly, for example with tool
name `mcp__example__resource_read`, resource `mcp:resource:docs://guide/intro`,
and—when the server is remote—the configured endpoint under that tool's
`egress` list.

## Using the terminal interface

```
   +--------------------------------------------------------------+
   | picogent   ses_01H...   build   anthropic/claude-sonnet-4-6  |
   +--------------------------------------------------------------+
   |                                                              |
   |  you                                                         |
   |    add a healthcheck endpoint and test it                    |
   |                                                              |
   |  assistant                                                   |
   |    I will add a /health route and a test.                    |
   |    > read   src/main.rs                                ok    |
   |    > edit   src/main.rs                                ok    |
   |    > shell  cargo test                                 ok    |
   |                                                              |
   +--------------------------------------------------------------+
   | > _                                                          |
   +--------------------------------------------------------------+
   | build | 12.4k in / 3.1k out | $0.08 | Tab sessions           |
   +--------------------------------------------------------------+
```

### Keys

| Key | Action |
|---|---|
| `Enter` | Send the message, or run a slash command. |
| `Esc` | Interrupt a running turn; otherwise start picking a message. |
| `Tab` | Open the session list. |
| `Up` / `Down` | Scroll the transcript. |
| `PageUp` / `PageDown` | Scroll a page at a time. |
| `Ctrl+N` | Start a new session. |
| `/` or `:` | Open the command palette. |
| `Ctrl+C` | Quit from anywhere. |

In a permission prompt, `y` allows once, `a` allows always, and `n` or `Esc`
rejects. In a question from the model, `Tab` moves between options and the
text field, arrows move, and `Enter` submits.

Attach workspace context by typing `@{path}` in a prompt. Select a bounded
text range with `@{path#L10-L20}`; ranges are one-based, inclusive, and limited
to 200 lines. Attach a directory with `@{path/}` to include an ignore-aware file
listing (up to 500 files and 64 KiB). Git ignore rules and `.picogentignore`
patterns control which paths appear in file selection and directory listings;
`/context preview` labels a directory listing with its visible file count and
the applied ignore rules. Ignore patterns do not restrict what tools can
access. The model can then read selected files with its normal tools. The TUI
also accepts image files and clipboard images when the selected model supports
image input.

### Slash commands

| Command | What it does |
|---|---|
| `/new` | Start a new session. |
| `/interrupt` | Stop the running turn. |
| `/jobs` | Watch a background command's output. |
| `/skills` | Name a skill to use on the next message. |
| `/commands` | List the commands you have defined. |
| `/extensions` | Install, inspect, or enable/disable extension bundles from the TUI. |
| `/sessions` | Switch session; press `/` in the picker to filter by title, ID, or agent. |
| `/tree` | Browse sessions grouped by fork lineage; press `t` in the picker to switch between tree and recent-session order. |
| `/search <text>` | Search message text and tool output across workspace sessions. Open a result through `/sessions` by filtering on its session ID. |
| `/check <command>` | Run a workspace check through the current session's shell permission and sandbox policy. |
| `/export [markdown|json] [path]` | Export the complete current session transcript; defaults to a Markdown file in the workspace. |
| `/share [json] [--no-redact] [path]` | Write a local HTML or JSON share artifact with best-effort secret redaction by default. Inspect it before sending; detection is not exhaustive. |
| `/copy` | Copy the latest assistant response to the system clipboard. |
| `/rename` | Rename this session. |
| `/fork` | Copy this session and switch to the copy. |
| `/revert` | Empty this session's transcript. |
| `/undo` | Take back the last revert. |
| `/delete` | Delete this session, after asking. |
| `/compact` | Summarise the transcript now. |
| `/context` | Estimate recent transcript tokens, show a content breakdown, and compare with the model's catalog context limit. |
| `/plan <task>` | Ask the read-only planning agent for a checklist and save it with this session. |
| `/implement` | Approve the saved plan and send its incomplete steps to the implementation agent. |
| `/tasks` | List this session's persistent coding tasks. |
| `/tasks graph` | Show the dependency graph as parallel stages and prerequisite links. |
| `/tasks review <id>` | Start the read-only review agent for a successfully run task. |
| `/tasks add <text>` | Add a task; use `--depends ID,ID` to record prerequisites. |
| `/tasks run <id>` | Send the selected task to the current agent and link its transcript messages to the task. |
| `/tasks done <id>` / `/tasks reopen <id>` | Change a task's completion state while respecting prerequisites. |
| `/tasks remove <id>` | Remove a task that no other task depends on. |
| `/delegations` | List subagent sessions started by this session. |
| `/delegations <session-id>` | Inspect the selected child session's latest assistant result. |
| `/agents` | List agents, or switch with `/agents <name>`. |
| `/model` | List models, or switch with `/model <id>`. |
| `/queue` | Show what is waiting to be said. |
| `/stats` | Show token categories, cache use, per-model cost, and recent daily usage. |
| `/diff` | Read the last file this session changed. |
| `/review` | Review changed files and bounded tool outputs from the latest turn; open a file diff with Enter. |
| `/mcp` | Show which MCP servers are connected. |
| `/reload` | Re-read config and reconnect MCP servers. |
| `/theme` | Cycle through color themes for this run. |
| `/quit` | Leave Picogent. |

Planning steps may mark prerequisites with `(depends on: 1, 2)`. The plan panel
shows these links and blocks completion until the referenced steps are marked
complete.

`/tasks` keeps a separate durable checklist for the current session. Those
coding tasks are distinct from the daemon's timed scheduled tasks. `/tasks run`
submits one task as a normal turn and links the resulting user and assistant
message IDs; it leaves completion for the user to confirm with `/tasks done`.
If the TUI disconnects, reconnecting reconciles an ended run against the
transcript and marks it for review.

`/delegations` makes subagent work inspectable from the parent session. It lists
the child session IDs, agent names, task titles, token use and cost; passing a
listed ID shows that child's latest assistant result. IDs are checked against
the current session's direct children before the transcript is loaded.

The palette filters on both command names and descriptions, and the command it
highlights is the command it runs. Those two lists used to be different, which
is the worst class of bug a picker can have.

## How it is put together

The executable owns argument parsing, daemon startup, CLI output, and the
terminal application. The daemon owns execution and persistence. UI processes
send typed local RPC requests and can disconnect without taking admitted work
with them.

```
   crates/picogent/src/
     cli.rs          command tree and front-end selection
     daemon_control  executable-specific daemon startup
     commands.rs     formatting for daemon responses
     tui/            terminal interface
```

`picogent-engine` owns the supervisor, user and workspace hosts, runtime
initialization, scheduling, and shared run lifecycle. The CLI, TUI, and ACP
connect through client APIs; none dispatches directly into engine command
handlers. `picogent-app-client` assembles product configuration snapshots and
provides application-level client behavior and renders exported transcript
artifacts. It does not own daemon state.

The engine and store are the published `neurust` and `neurust-store` crates.
Picogent's tools are maintained in this workspace as `picogent-tools`, and
they depend on Neurust's SDK and storage crates. Resolved dependency versions
are recorded in `Cargo.lock`.

The local daemon wire contract is isolated in `picogent-protocol`, which has
no engine, database, or sandbox dependency. It owns the v1 JSON envelopes,
length-prefixed framing, protocol mismatch response, frame limits, and shared
engine-independent response DTOs for agent discovery, transcript search,
check results, shell output, and interaction answers, plus session-creation,
prompt-submission, and headless-run envelopes. Permission names remain strings
at the protocol edge; prompt bodies remain opaque until the daemon validates
them against Neurust's runtime model. The
`picogent-client` SDK exposes this protocol contract and depends only on the
protocol and transport layers. Applications that need only IPC build without
the engine, database, or platform sandbox crates. The SDK includes injected
`WorkspaceRpcClient` and `SessionRpcClient`
handles for health, session creation/listing, prompt submission, transcript
reads, permission-mode changes, rename, interruption, close, delete, and
durable event following; they accept host-provided config snapshots and do not
launch the daemon. The TUI owns Picogent-specific config assembly and typed
operations through `picogent-app-client`; transcript formatting and share
artifact generation happen on the client side. Headless `run` and
`review` prepare and stream submissions with a snapshot built by the executable.
ACP uses `picogent-client` directly; the executable owns daemon startup and
presentation. The daemon handles the
same request through `RunService`, which also serves interactive and scheduled
execution.

### The four ports

The engine persists through four traits and names none of the implementation's
types:

- `EventLog` -- the durable, ordered record.
- `Transcript` -- the read model, reconstructible from the log.
- `Inbox` -- the durable prompt queue.
- `State` -- the engine's own small persisted state.

`neurust-store` is the reference implementation. The conformance suite it must
pass lives in the engine, so the contract is not defined by the
implementation. A host that wants no persistence at all uses the in-memory
implementation the engine carries.

### The toolbox is optional

The engine knows the tool protocol and nothing about which tools exist. A host
that wants an agent talking to its own service takes `neurust` alone and gets
no `rusqlite` in its dependency tree and no tool that can touch the disk.

### Audited operating-system boundary

Neurust forbids unsafe code. Picogent's platform launchers use small unsafe
blocks for operating-system APIs; workspace lints deny unsafe code elsewhere,
and CI checks that these blocks stay inside the audited platform modules.

## Building from source

Requirements:

- Rust 1.98 or newer (edition 2024).
- A C toolchain for the bundled SQLite build.

```sh
cargo build --workspace --release
cargo test --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo doc --workspace --no-deps
```

The release profile uses fat LTO, one codegen unit, `panic = "abort"` and
stripped symbols. The result is a small single binary with nothing to install
beside it.

## Testing and CI

CI runs formatting, Clippy, builds and tests on Linux, macOS and Windows.
Native FreeBSD and OpenBSD jobs check their platform code; Linux runs
Bubblewrap acceptance tests with delegated cgroups, and Windows exercises
AppContainer workers. Separate jobs check tracked Rust line endings, keep
unsafe code inside the audited OS boundary, and verify the declared minimum
Rust version.

The test job also runs `docs_index`, which checks that every root document is
linked from this README and every link resolves, and `versioning`, which checks
that the documents quote the declared version.

The test suite is deliberately close to behaviour. A test that calls a helper
directly proves the helper works; it does not prove the program calls it. The
tests in this repository are written to drive the dispatch, the key router and
the event loop, because those are where the wiring bugs live.

## Design notes

These are the decisions that explain the shape of the code.

**A patch tool, because models already know how to write one.** The patch tool
takes the diff format models are trained on and resolves every hunk before
writing.

**A formatter runs after every write, when enabled.** Do not leave styling to
the AI model, as it can make mistaks or have styling biases. We run a proper,
deterministic formatter (if configured), to make sure that any change that
lands is conforming to the project style.

**Cache breakpoints where they help.** The system prompt is split into a
stable half and a volatile one, with cache markers on the breakpoints worth
reusing. Most of a long session is stable.

**Skills loaded when needed.** Picogent presents a catalog and loads a skill's
instructions only when the model requests it or the user names it. Unrelated
skill text stays out of each request.

**Tools that shrink, rather than truncate.** Large output goes to a file and
the model is told the path, so the part that matters survives.

## What this release guarantees

Configuration schemas are versioned separately from the crate release. The
current v2.3.0 user/workspace schema and its system-policy companion define the
strict TOML surface; breaking key changes and migrations are recorded in
[`CHANGELOG.md`](./CHANGELOG.md). SQLite schema changes use append-only
migrations.

The version has one home: `[workspace.package]` in the root `Cargo.toml`.
`--version`, the outbound `User-Agent` and the published crate metadata all
read it, and `tests/versioning.rs` fails the build if any document quotes a
different number, and we intend to strictly keep the SemVer format. If we make
a breaking change, we will announce the branching, and we may provide some
bug fix support for the older versions, depending on arbitrary project policy
that will be decided and announced strictly as needed.

## What this release is not

Picogent lacks a few features some users may expect:

- **No general plugin system.** Hosts can provide Neurust tool and sandbox
  implementations, but Picogent does not load third-party plugins.
- **No LSP.** Diagnostics would be the single largest quality win available
  and they are not here.
- **No remote API or cross-device service.** The optional system daemon uses
  local IPC; it does not expose sessions over the network.

## Contributing

Contributions are welcome. The project is small enough that a focused patch is
usually better than a broad one, and the documents beside the code explain why
things are the way they are.

### Before you start

Check [`CHANGELOG.md`](./CHANGELOG.md) for what changed recently.

### Development loop

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
```

Run the narrow test first while you iterate, then the workspace before you
finish. A change to the engine should be tested in the core's workspace, not
only through the product.

### Style

- Match the surrounding code. The codebase has opinions about naming,
  comments and error messages, and they are visible in every module.
- Comments explain why, not what. A comment that restates the code is noise.
- No `unsafe`. The lint policy denies it and CI checks for it.
- No `todo!()`, `unimplemented!()` or `dbg!()` in committed code.
- Keep error messages actionable. Say what failed, where, and what to do.
- Use ASCII in user-facing output unless the surrounding code already uses a
  symbol deliberately.

### Tests

- Add a test for the behaviour you changed, not for the helper you extracted.
- Prefer driving the dispatch, the key router or the event loop when the bug
  was a wiring bug.
- Doctests count. Examples in crate documentation are compiled and run.
- A guard that checks nothing must not be able to pass. If you write a test
  that scans files, assert that it found files first.

### Documents

The root README is an index of the repository's documents, and a test checks
it in both directions: every root document is linked from a list row, and
every link resolves. If you add a document, add one row. If you rename one,
update the row.

The version in the documents must agree with `[workspace.package]`. Do not
quote a different version in a status line.

### Commits and reviews

- Keep a commit to one idea.
- Say what changed and why in the message.
- Do not mix a refactor with a behaviour change.
- If you change a contract, update the document that states it.

### Where to put a change

| Change | Repository |
|---|---|
| Terminal interface, CLI, product paths, product config | `crates/picogent/` |
| Agent loop, providers, permissions, MCP, skills, ports | Neurust repository: `crates/neurust/` |
| Picogent built-in tools and workers | `crates/picogent-tools/` |
| Neurust sample tools | Neurust repository: `crates/neurust-tools/` |
| SQLite schema, queries, conformance suite | Neurust repository: `crates/neurust-store/` |

The core is a separate project. A change that belongs there should be made
there, with its own tests and its own changelog entry.

## Troubleshooting

**"none configured (set `model` or export a provider API key)"**

No model was chosen and no provider key was found. Set `model` in
`picogent.toml`, pass `--model`, or export the key for a provider you want to
use.

**A headless run refuses to use a tool.**

Headless runs deny permissions by default. Use `--auto` for trusted automation,
or add an explicit `allow` rule to the configuration.

**"cannot put the terminal into raw mode"**

The terminal interface needs a real terminal. Use `picogent run "..."` for a
non-interactive environment.

**An MCP server is reported as unavailable.**

The server failed to start or could not be reached. The warning names it. Fix
the command or URL, then run `/reload` in the terminal interface or restart.

**`sandbox` fails.**

It needs a container runtime. It refuses to fall back to running code on the
host, because unconfined execution wearing the name of a sandbox is worse than
no sandbox.

**A configuration key is reported as unknown.**

The key is not one Picogent reads. Check the spelling against the configuration
section, or check [`CHANGELOG.md`](./CHANGELOG.md) if it was removed. Set
`PICOGENT_LOG=info` to see configuration warnings on stderr.

**A session was interrupted by a crash.**

Start Picogent again. Recovery reopens the session and says what it did. The
interrupted model call is not replayed, because that request was never
recorded.

## Documents

- [`crates/picogent/README.md`](./crates/picogent/README.md) -- package-specific installation and usage.
- [`CHANGELOG.md`](./CHANGELOG.md) -- what changed in each release.

## Licence

MIT. See [`LICENSE`](./LICENSE).
