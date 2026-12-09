# Changelog

All notable changes to this project are recorded here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
the project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
with one departure, stated below.

---

## Unreleased

### Added

**Versioned configuration schemas.** The current v2.3.0 schema covers user and
workspace config; a separate schema adds the system-only `security` ceilings
without making that section valid in client config. Earlier schema versions
remain checked in for compatibility. These files are the source artifacts for
the schema URLs in their `$id` fields.

### Fixed

**System security policy survives config projection.** Picogent now retains the
administrator's `[security]` section for policy enforcement while excluding it
from Neurust's typed config. Client snapshots are rejected if they try to supply
that administrator-only section.

**Moved to Neurust as an external core.** The engine, the built-in toolbox and
the SQLite store were re-architectured into an AI SDK, and now picogent itself
uses that same infrastructure.

The entries below were written while the core still lived here, so they name
crates and paths as they were then. The core's half of them moved with the code.

### Changed

**Host settings now use a generic extension namespace.** Neurust no longer
defines Picogent's terminal theme and layout preferences. Picogent stores them
under `[extensions.picogent.tui]`; Neurust preserves namespaced host tables and
validates only its own engine and tool settings. The former top-level `theme`
and `[tui]` keys are rejected with a migration hint.

**Configuration keys now follow TOML naming.** User, workspace, and
administrator configuration use snake_case consistently across Picogent and
Neurust. The previous camelCase spellings and legacy provider aliases are
rejected; IPC and persisted event payloads remain JSON.

**The Unix administrator config root is `/usr/local/etc/picogent`.** Linux
installations upgrading from `/etc/picogent` must move `daemon.toml` and system
`picogent.toml` before starting the daemon so administrator policy remains
active.

**Platform sandbox limits are documented.** The README now describes Linux's
Bubblewrap and cgroup requirements, the BSD filesystem-only profiles, and the
degraded Windows shell trust boundary.

**The core is documented with examples that run.** Twenty-nine examples across
the core's crates, every one of them a doctest, so `cargo test` checks them. An
example that is not run is a comment that is not checked; writing the
projection example caught that the payload shape it assumed was not the one the
code reads.

The engine's example shows the whole of what a host provides: an identity, four
ports, a tool set and a workspace. The store's shows opening the database and
running the conformance suite against it. The toolbox's shows building the
built-in set. The product's shows the identity, the runtime and the dispatch.
The ports each have one, and the log has a working implementation of it.

The engine's crate doc also said "Picogent core" and named a CLI and a TUI that
are now one binary. It says what the crate is now.

**The built-in tools moved to their own crate.** `picogent-tools` holds
`read`, `write`, `edit`, `patch`, `glob`, `grep`, `shell`, `webfetch`,
`browser`, `sandbox`, `websearch`, `skill`, `question` and `task` — and the
search machinery `websearch` needs. The engine knows the *protocol* — the
`Tool` trait, the context a tool runs in, the configuration the host wrote —
and nothing about which tools exist. So a host that wants a filesystem and a
shell takes the toolbox; a host that wants an agent that talks to its own
service does not, and gets an engine with no tools in it at all.

The *schema* of the configuration stayed with the engine, because a host's
configuration describes the tools it wants: the formatter's configuration, the
sandbox's limits, a search provider's configuration, and the shell's helpers
all moved into the engine's own `config` and `shell` modules. The toolbox reads
them; it does not define them.

**The engine depends on no storage.** It used to name `picogent_store::Store`
in its public API, call two dozen methods on it, and read the projected rows
out of it directly. A product that wanted its own persistence could not have
it: it got Picogent's schema, Picogent's SQL and Picogent's database file,
whether it wanted them or not.

The seam is now four traits, and the engine names none of the
implementation's types:

- `EventLog` — the durable, ordered record. `append` writes a fact and the
  projection it implies in one transaction, so a read model can never disagree
  with the log.
- `Transcript` — the read model. A projection of the log, and reconstructible
  from it.
- `Inbox` — the durable prompt queue. The one thing here that is *not* a
  projection.
- `State` — the engine's own small persisted state: the permission rules the
  user saved, whether they consented to a hosted search provider, and which
  instruction blobs have already been sent.

A consumer of the engine compiles no SQLite, and the core's `no_store.rs` test
fails the build if it starts to.

**The engine carries the vocabulary.** `Message`, `Part`, `MessageWithParts`,
`Session`, `TokenUsage`, `Role`, `PartKind`, `ToolStatus`, `Project`,
`SavedPermission` and `Stats` were the store's types, and
`SessionManager::create` returned a `picogent_store::Session`. They are the
engine's now, and the store re-exports them.

**The projection is typed.** The store used to match on an event's kind and
read its payload field by field — the engine's *meaning* wearing the store's
*clothes*. The engine now says what a fact means, as a typed `Projection`, and
the store says how to write that meaning down. A typed delta cannot be
mismatched with its payload.

**The engine carries an in-memory implementation of the four ports.** A host
that wants no persistence gets one, and the engine's own tests use it — which
is also what lets the engine depend on no store at all, dev-dependencies
included: a dev-dependency cycle makes Cargo build the engine twice, so a
trait from one copy is not a trait from the other.

**The `Tx` associated type moved off the trait the engine holds.** A trait
with an associated type cannot be held as `dyn Trait` without the holder
naming the implementation's transaction type — which is exactly what the
engine must not do. So the transaction type lives on a second trait,
`ProjectionSink`, which the implementation writes its projection code against,
and the guarantee it expressed — a fact and its projection are one write — is
now expressed in `EventLog::append`'s contract and checked by the store's
tests. The guarantee did not weaken; it moved from a type the engine could
not hold to a contract the engine can hold.

**The engine is branding-agnostic.** It does not know its own name, its own
file layout, or its own configuration file names. The host tells it — the
name, the version, where its files go, and which files to look for — and
everything that used to be hardcoded follows: the user agent, the container
name and label, the browser profile directory, the spill directory, the MCP
client handshake, the system prompt's opening line, the project's dot-directory
for commands and skills, and the instruction file names.

The identity is *carried*, not global. `ToolContext` and `SessionManager` hold
an `Arc<Identity>`, so two hosts in one process get two user agents, two sets
of paths, and two temporary directories. A `static` would have passed the same
tests and broken the promise.

`picogent-engine`'s public surface changes accordingly: `SessionManager::new`,
`Config::load`, `Config::load_with_global`, `ToolRegistry::from_config`,
`ToolRegistry::from_config_with_consent`, `provider::Registry::build`,
`search::from_config`, `McpRegistry::connect_all`, `McpClient::connect`,
`prompt::system`, `agent::load`, `agent::builtins`, `discover_skills`,
`discover_commands`, `command::load`, `instructions::discover`,
`instructions::discover_in`, `tool::resolve_path`, `tool::expand_home`, and
the `tool::spill` functions all take the identity or the host's paths.

`picogent_engine::USER_AGENT` is gone: the user agent is the host's, and a
constant in the engine is a name in the engine.

**One binary.** The terminal interface and the command-line interface were two
programs with two wirings. They are now one program with one wiring: `picogent`
with no arguments opens the terminal interface, and `picogent run "..."` is
headless. The released binary grows by about a megabyte, because the terminal
interface's dependencies are linked into it rather than into a second
executable nobody downloaded.

**The terminal interface now honours the configuration.** It built its tools
with the built-in defaults, so five sections of the user's configuration were
parsed, validated, serialised and then discarded: `websearch`, `sandbox`,
`shell`, `tools` and `formatter`. A setting that looks like it works is worse
than one that is refused. All five now reach the tools they name.

**`--directory` now does something.** It named a workspace and was ignored;
the working directory was always the process's own.

### Fixed

**An agent written as a markdown file was never found.** `Config::load`
built the list of directories to search and then dropped it, so `config.dirs`
was always empty. An `AGENTS.md`-style agent definition and a relative
`instructions` entry both depended on it.

**The crates could not be published.** The internal dependencies were path
dependencies with no version, which `cargo publish` refuses, and the release
workflow ran `cargo publish` at a virtual workspace root, which it also
refuses. The dependencies now carry a version, and `tests/versioning.rs` fails
if the two ever disagree. Only `picogent` is published from this repository;
the core publishes from its own.

### Removed

**`picogent-tui` and `picogent-cli` are no longer published crates.** Both are
gone as crates: the terminal interface is `picogent/src/tui/`, and the
headless commands are `picogent/src/commands/`. Anyone depending on
`picogent_tui` or `picogent_cli` as a library has to move to `picogent`.

**`picogent-core` is now `picogent-engine`.** The crate is not a domain core;
it is the part of the system that knows how to run a turn.

**`picogent_engine::paths` is gone.** The engine has no file layout of its
own. The layout moved to the product, where it belongs.

---

## 1.0.0 — 2026-10-16

The first tagged release. Everything below is in it; there is no earlier version
to migrate from.

**A note on the version number.** There was no `0.x` release, so there is no
`0.x` upgrade path and no deprecation window to speak of. `1.0.0` marks the
point where the shape is settled, not a claim that nothing will change — see
"What is not stable" below.

### Added

**A patch tool.** Models emit diffs; `util::diff` could compute one and had no
way to read one, so a format every model is trained on was unavailable. Takes
adds, updates, moves and deletes across several files in one call. Every hunk is
resolved against the filesystem before anything is written, so a patch that
fails on its third file leaves the first two untouched — a half-applied patch
leaves the model reasoning about a repository state it cannot see.

**A post-edit formatter.** Six built-ins (`rustfmt`, `gofmt`, `shfmt`, `nixfmt`,
`black`, `prettier`), each claimed only when the project has its own
configuration file, and resolved against the repository root so an unrelated
project further up the tree cannot claim a file in this one. Off by default;
`formatter = true` runs the table, a map configures it by name, and a configured
`command` replaces detection entirely. A formatter that cannot start does not
fail the write that preceded it.

**User-defined commands.** A markdown file under `commands/`, `command/` or
`.picogent/commands/` becomes `/name`, with `$1..$9` and `$ARGUMENTS`
substitution and `` !`command` `` shell interpolation. `agent:` and `model:` in
the frontmatter switch the session.

**Lazy skill disclosure.** Skills are a catalogue in the system prompt rather
than their full text, loaded on demand by a `skill` tool or an `@name` mention.
The cost of the old shape grew with every skill a user added, and was invisible
until the bill arrived.

**Tool-output spill-to-file.** Output too large to send is written under the
data directory and the path is returned, so the part that matters survives
instead of being discarded from the end. Seven-day retention.

**Prompt cache breakpoints.** The system prompt is split into a stable half and
a volatile one, with `cache_control` placed on the breakpoints worth reusing.
Anthropic only, and the first two tiers of prompt caching do not behave the same
way across providers.

**A UTF-8 BOM handled properly, everywhere.** It was three tools failing in three
different ways: `patch` could not touch line 1 of a marked file at all, `write`
dropped it silently, and `edit` worked only by accident. `read` was also handing
the marker to the model as an invisible character, so whether it reproduced the
marker on the way back was a coin flip. The marker now never reaches the model or
a matcher, and comes back because the file had it.

**CRLF-preserving edits.** `read` shows the model `\n` whatever the file has, and
the matcher compared those bytes against raw ones — so on a CRLF file every edit
fell through to the tolerant tier and rewrote the file's line endings. One LF
line per edit, and every diff afterwards showed the damage. Matching now runs
against an LF view with offsets mapped back, and replacement lines take their
endings from the region they replace.

**A `/skills` picker and a `/commands` listing.** Selecting a skill injects it
unconditionally, because a skill the user picked is a skill they meant.

### Changed

**`boundary_path` grew a `boundary_paths` sibling.** `patch` acts on every file
it names, and a check that stopped at the first would let a patch name one file
inside the workspace and one outside it while still reporting that the boundary
was enforced. `boundary_path` remains, defaulting through to the new method, so
the fifteen single-path tools are unchanged.

**`patch` is gated as `edit` rather than as `patch`.** One permission rule
covering all three ways of changing a file is what a user means when they write
one.

**CI runs on Linux, macOS and Windows.** Windows is not incidental: a CRLF file
losing its line endings on every edit is the kind of bug only a Windows run
finds, and this project was developed on it.

**Tests run with `--no-fail-fast`.** One red binary used to hide the state of the
other forty-four, and the report said "1 failed" when in fact one binary failed
and forty-three never ran.

### Fixed

**Two races in the suite.** A TUI test asserted a view said "running" by starting
a process that slept three seconds and rendering after — so under a full-workspace
run the window elapsed, the view correctly said "exited", and the test failed. It
was measuring the scheduler; it is now built from a constructed job state, and
the binary is 2.4 seconds faster. The background-job sweep chose which job to
drop by a millisecond clock, so jobs started in the same millisecond tied and the
tie was broken by hash ordering; jobs now carry a monotonic sequence.

### Removed

**The plugin system.** `plugin.rs` was 111 lines that walked a directory, logged
filenames, and implemented a compaction hook as a `tracing::debug!`. It was the
only place this project shipped an API surface that did nothing, and a surface
that advertises a capability and does not is worse than no surface. The
deferral rationale is recorded on `registry.rs`, which is where a plugin system
would attach.

### Fixed, but the version had no single source

The project version lived in `[workspace.package]` and was already inherited by
every crate and read through `CARGO_PKG_VERSION` everywhere — but nothing
*enforced* that. Cargo permits a member to declare its own version alongside
inheriting one, and the literal silently wins for that crate alone.
`tests/versioning.rs` now fails the build if any member declares a literal
version, if the declared version is not a plain semver triple, if a document
quotes a different one, if the `User-Agent` disagrees, or if the on-disk schema
version is ever made to track the crate version — the two count different things
and coupling them would mean a patch release forcing a schema change or a schema
change forcing a major release.

### What is stable from 1.0.0

Semantic Versioning says 1.0.0 promises a stable interface. This release makes
that promise for three surfaces, and backs two of them with tests:

- **The SQLite schema.** `picogent_store::VERSION` counts migrations, is
  append-only, and is unrelated to the crate version — `tests/versioning.rs`
  fails if the two ever coincide. Migrations from any released version upgrade
  cleanly, and that is a test (`fresh_database_reaches_the_current_version`,
  `every_prior_version_upgrades_to_the_current_version`), not a convention.
  Migrations may be **added** on any release; existing ones are never edited.
- **The configuration keys.** Every key in 1.0.0 stays readable and keeps its
  name. New keys may be added. A key that has to go goes through `REMOVED_KEYS`,
  which produces "this has been removed, delete it" rather than "this looks like
  a typo". The 1.0.0 set is frozen in `tests/versioning.rs`, and the same test
  checks the *other* direction — a key listed but with no field behind it is the
  `autoupdate` shape, which parses, serialises and does nothing.
- **Tool names and the CLI surface.**

### What is not stable

- **The meaning of a configuration key.** A test can prove a key still exists and
  is still read. Nothing can prove it still means what it meant, and a redefinition
  would break you while every check stayed green. This is code review's job, not
  the suite's.
- **Markdown frontmatter semantics.** The field names on agents, commands and
  skills are stable; what a field *does* is not part of the promise.


---

[Unreleased]: https://github.com/SurenaSKQ/picogent/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/SurenaSKQ/picogent/releases/tag/v1.0.0
