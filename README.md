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

It is one binary with two front ends: an interactive terminal interface and a
set of headless commands for scripts, CI and automation. Both are views of the
same runtime, built the same way, sharing one configuration, one database, one
tool registry and one event bus.

Picogent is also the first consumer of **neurust**, a set of Rust crates that
carry the agent engine, the built-in toolbox and the SQLite store.

The neurust SDK was split from picogent. You can use it to develop your own
agentic software today! See more at: neurust


## Contents

- [What Picogent is](#what-picogent-is)
- [Quick start](#quick-start)
- [The two front ends](#the-two-front-ends)
- [Command reference](#command-reference)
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

Picogent is a single-user, local agent harness. You run it, you watch it work,
and when it finishes you have a transcript on disk that you can inspect, replay,
fork or revert.

The product surface is deliberately small:

- **One binary.** `picogent` with no arguments opens the terminal interface.
  `picogent run "..."` is headless. There is no second program to install.
- **One workspace at a time.** The `--directory` flag chooses the workspace.
  Sessions are grouped by project, and the project is derived from the
  workspace path.
- **One user.** There is no authentication layer, no multi-user mode and no
  remote access. Provider API keys come from the environment.
    (We are working on a more convenient method!)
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

The simplest path is to set a model in `picogent.json`:

```json
{
  "model": "anthropic/claude-sonnet-4-6"
}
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
| `picogent run [PROMPT]` | Run one session headlessly. |
| `picogent sessions` | List recent sessions for this project. |
| `picogent session <ID>` | Print one session's transcript. |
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

## Configuration

Picogent reads JSON, with comments allowed. Files are merged from lowest to
highest precedence:

1. The global configuration directory.
2. Each ancestor of the workspace, from the root down.
3. The workspace itself.

The global directory is `~/.config/picogent` on Unix and
`%APPDATA%\picogent` on Windows. The project's own dot-directory,
`.picogent/`, is searched before the project root. For compatibility,
`opencode.json`, `opencode.jsonc` and `.opencode/` are also read.

The file name is `picogent.json` or `picogent.jsonc`. The repository's
[`picogent.json`](./picogent.json) shows the full shape; a smaller file is
usually enough:

```json
{
  "model": "anthropic/claude-sonnet-4-6",
  "smallModel": "openai/gpt-3.5-turbo",
  "defaultAgent": "build",
  "formatter": true,
  "permissions": {
    "rules": [
      { "action": "read", "resource": "*", "effect": "allow" },
      { "action": "shell", "resource": "cargo *", "effect": "allow" }
    ]
  },
  "limits": {
    "maxSteps": 100,
    "compactionThreshold": 0.8
  }
}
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

`$schema`, `model`, `smallModel`, `defaultAgent`, `theme`, `username`,
`instructions`, `disabledProviders`, `shell`, `formatter`, `websearch`,
`sandbox`, `provider`, `agent`, `permissions`, `limits`, `retry`, `mcp`,
`tui`, `experimental`.

The nested sections with stable keys are `tui`, `shell`, `sandbox`, `limits`
and `retry`. The exact key sets are frozen at 1.0.0 and checked by
`tests/versioning.rs`, so an existing configuration keeps working.

Choose a TUI palette with `tui.theme` (or the top-level `theme` key):
`dark`, `light`, `ayu-dark`, `ayu-mirage`, `ayu-light`, `gruvbox-dark`,
`gruvbox-light`, `nord`, `solarized-dark`, or `solarized-light`. Short family
names such as `ayu` and `gruvbox` select their dark variants. A non-`auto`
`tui.themeMode` takes precedence for compatibility; the interactive settings
editor writes the selected palette there. For example:

```json
{
  "tui": {
    "themeMode": "gruvbox-dark"
  }
}
```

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

```json
{
  "provider": {
    "anthropic": {
      "apiKey": "${ANTHROPIC_API_KEY}",
      "timeoutMs": 60000
    }
  },
  "disabledProviders": []
}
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

```json
{ "action": "write", "resource": "src/**", "effect": "allow" }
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

## Tools

The built-in toolbox is a separate crate, `neurust-tools`, so a host that does
not want filesystem access does not compile it. Picogent includes it.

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
| `browser` | Render a page in a local headless Chromium-family browser. |
| `sandbox` | Run code in a container with real containment. |
| `websearch` | Query a configured SearXNG instance. |
| `skill` | Load a skill's instructions on demand. |
| `question` | Ask the user a question and wait for an answer. |
| `task` | Delegate a bounded task to a subagent session. |

Two of these deserve a note.

`patch` resolves every hunk before it writes anything. A patch whose third file
has a bad context leaves the first two untouched, because a half-applied patch
leaves the model reasoning about a repository state it cannot see.

`browser` drives the Chromium-family browser already installed on the machine,
in headless mode, with a virtual time budget so JavaScript can settle before
the DOM is captured. It cannot click or type. It renders a URL, which is the
capability it claims. If no browser is installed it fails loudly.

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
- `.opencode/skills/` in the workspace.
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

`AGENTS.md` files are discovered from the workspace and its ancestors, and
from configured instruction references. Their contents are part of the system
prompt. In each directory the first file found wins, in the order `AGENTS.md`,
`PICOGENT.md`, `CLAUDE.md`, so a project that already has agent instructions
is not given two competing sets.

## MCP servers

Model Context Protocol servers can contribute tools. A server is configured
under `mcp`:

```json
{
  "mcp": {
    "example": {
      "type": "stdio",
      "command": ["example-mcp-server"],
      "environment": { "TOKEN": "${EXAMPLE_TOKEN}" },
      "timeoutMs": 5000
    },
    "remote": {
      "type": "http",
      "serverUrl": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer ${TOKEN}" }
    }
  }
}
```

A server that fails to start is reported before any turn begins, and again by
`/mcp`. It is not fatal, but it is never silent: a capability the model can see
must not be one that quietly does nothing. `/reload` reconnects servers and
applies the result as registry edits, so an MCP server that failed at startup
can be fixed without restarting Picogent.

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

### Slash commands

| Command | What it does |
|---|---|
| `/new` | Start a new session. |
| `/interrupt` | Stop the running turn. |
| `/jobs` | Watch a background command's output. |
| `/skills` | Name a skill to use on the next message. |
| `/commands` | List the commands you have defined. |
| `/sessions` | Switch session. |
| `/rename` | Rename this session. |
| `/fork` | Copy this session and switch to the copy. |
| `/revert` | Empty this session's transcript. |
| `/undo` | Take back the last revert. |
| `/delete` | Delete this session, after asking. |
| `/compact` | Summarise the transcript now. |
| `/context` | Show how much of the context window is used. |
| `/agents` | List agents, or switch with `/agents <name>`. |
| `/model` | List models, or switch with `/model <id>`. |
| `/queue` | Show what is waiting to be said. |
| `/stats` | Show token and cost usage. |
| `/diff` | Read the last file this session changed. |
| `/mcp` | Show which MCP servers are connected. |
| `/reload` | Re-read config and reconnect MCP servers. |
| `/theme` | Cycle through color themes for this run. |
| `/quit` | Leave Picogent. |

The palette filters on both command names and descriptions, and the command it
highlights is the command it runs. Those two lists used to be different, which
is the worst class of bug a picker can have.

## How it is put together

The product crate is small on purpose. It wires the core into a binary and
owns the product decisions: the name, the file layout, the terminal interface
and the headless commands.

```
   crates/picogent/src/
     cli.rs          command tree and front-end selection
     runtime.rs      one config, one store, one bus, one tool registry
     identity.rs     the name, version and paths the engine is told
     paths.rs        where Picogent's files go
     settings.rs     TUI preferences, resolved once from config
     theme.rs        named color themes
     commands/       headless commands
     tui/            terminal interface
```

The runtime is built once and handed to whichever front end the arguments
select. Commands never open their own database: two handles mean two databases,
and saved permissions or sessions written through one would be invisible to
the other.

The engine, toolbox and store are the published `neurust`, `neurust-tools` and
`neurust-store` crates. Picogent depends on their crates.io releases, with the
resolved versions recorded in `Cargo.lock`.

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

### No unsafe

There is no `unsafe` anywhere in either repository. CI enforces that, along
with `clippy -D warnings`, `rustfmt`, and a declared minimum supported Rust
version that is actually tested rather than merely declared.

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

CI runs on Linux, macOS and Windows. Windows is not incidental: a CRLF file
losing its line endings on every edit is the kind of bug that only a Windows
run finds, and this project frequently ran into such issues during development.

The `check` job runs formatting, clippy, build, every test binary and the
crate docs on each platform. Separate jobs check that tracked Rust files use
LF, that no `unsafe` keyword appears in the source, and that the declared
minimum Rust version builds and tests.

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

From 1.0.0 the SQLite schema and the configuration keys are stable: existing
keys keep working and keep their names, and migrations are only ever appended.
New keys and new migrations may be added. [`CHANGELOG.md`](./CHANGELOG.md) says
exactly what is and is not covered, including the parts no test can enforce.

The version has one home: `[workspace.package]` in the root `Cargo.toml`.
`--version`, the outbound `User-Agent` and the published crate metadata all
read it, and `tests/versioning.rs` fails the build if any document quotes a
different number, and we intend to strictly keep the SemVer format. If we make
a breaking change, we will announce the branching, and we may provide some
bug fix support for the older versions, depending on arbitrary project policy
that will be decided and announced strictly as needed.

## What this release is not

Our 1.0 release is lacking a few major features you might expect:

- **No plugin system.** Currently in design phase, does not exist in 1.0.
- **No LSP.** Diagnostics would be the single largest quality win available
  and they are not here.
- **One user model.** Local, single-process. No sharing, no sync.
- **No server or remote API.** Picogent is a program you run, not a service
  you deploy.
  A local server for picogent would allow, for example, multi-device session
  monitoring and session migration, on a user's own home network. However,
  that is reserved as a feature sketch and no implementation is currently
  planned.
  It would also provide better error resilience, by process isolating the local
  backend into it's own process, as well as better sandboxing.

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
| Agent loop, providers, permissions, MCP, skills, ports | `tmp/neurust/crates/neurust/` |
| Built-in tools | `tmp/neurust/crates/neurust-tools/` |
| SQLite schema, queries, conformance suite | `tmp/neurust/crates/neurust-store/` |

The core is a separate project. A change that belongs there should be made
there, with its own tests and its own changelog entry.

## Troubleshooting

**"none configured (set `model` or export a provider API key)"**

No model was chosen and no provider key was found. Set `model` in
`picogent.json`, pass `--model`, or export the key for a provider you want to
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

**`browser` fails.**

It needs a Chromium-family browser installed locally. It does not download one
and does not ship a browser engine.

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
