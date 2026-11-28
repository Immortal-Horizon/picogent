# Picogent

A local coding agent in Rust. Picogent runs in your terminal, works with your
chosen model provider, and keeps a durable record of each session.

```
cargo install --path crates/picogent
picogent run
```

## What it is

Picogent is a single-user, local agent harness. Its terminal interface and
headless commands share one runtime. Sessions are stored in SQLite from an
append-only event log, so you can inspect and replay what happened.


```console
$ picogent run
$ picogent run "add a healthcheck endpoint and test it"
$ picogent run --continue                      # pick up the latest session
$ picogent run -s ses_01H... --format json     # headless, machine-readable
```

Everything a session does is recorded as a durable event log, so a session
survives the process and `picogent replay <id>` can print it back. That is the
difference between an agent you can inspect and one you have to trust.

| | |
|---|---|
| **Providers** | Anthropic, OpenAI, Gemini — selected per message, not per session |
| **Tools** | File and shell tools, patching, web fetch and browser rendering, sandbox, skills, subagents, and tools discovered from MCP servers |
| **Front end** | A terminal UI, and a headless mode that speaks JSON |
| **Permissions** | Per-action, per-resource rules with wildcards; every grant can be revoked |

## The parts that are unusual

Most of this is table stakes for an agent harness. Four things here are not, and
are the reason to look.

**A patch tool, because models already know how to write one.** The most
expensive mistake a model makes is reproducing a 400-line file to change one
line. It spends output budget it did not have and rewrites 399 lines as a side
effect. `patch` takes the file-oriented diff format models are trained on, and
resolves every hunk *before* writing anything: a patch whose third file has a bad
context leaves the first two untouched, because a half-applied patch leaves the
model reasoning about a repository state it cannot see.

**A formatter runs after every write.** A model reproduces text it read a turn
or two ago, so its indentation is a guess, and a project with opinions rewrites
it. Left alone, the model's next `read` disagrees with its own `edit` and it
spends a whole turn working out why. `formatter = true` runs the project's own
formatter and re-reads the result, so the model is told what actually landed.
Off by default — a feature that rewrites your files should be something you
turn on.

**Cache breakpoints where they help.** The system prompt is split into a stable half
and a volatile one, with `cache_control` placed on the breakpoints that are
actually worth reusing. Most of a long session is stable, and a provider will
re-read all of it every turn unless told otherwise.

**Skills loaded when needed.** Picogent presents a skill catalog and loads a
skill's instructions when the model requests it or the user names it with
`@name`, keeping unrelated skill text out of each request.

**Tools that shrink, rather than truncate.** When output is too large to send, it
goes to a file under the data directory and the model is told the path, so the
part that matters survives instead of being discarded from the end. Retention is
seven days.

## Getting set up

Set the provider key for the provider in use, such as `ANTHROPIC_API_KEY`,
`OPENAI_API_KEY`, or `GEMINI_API_KEY`, then choose a model in `picogent.json`.
[`picogent.json`](./picogent.json) shows the configuration shape.

`picogent config` inspects and edits configuration; `picogent agent` does the same
for agents. Configuration lives in `picogent.json` in the workspace, or globally
under your data directory, and a `--directory` chooses the workspace.

Agents, commands and skills are Markdown files with frontmatter, discovered from
the workspace and user directories. Use `/skills` in the TUI or refer to one by
`@name` in a prompt. Anthropic prompt caching marks reusable prompt sections and
eligible conversation history.

See the [product README](./crates/picogent/README.md) for package installation
and usage notes.

## Building from source

```sh
cargo build --workspace --release    # -> target/release/picogent
cargo test  --workspace
```

The build fetches the `neurust` core from GitHub. To work against a sibling
checkout of the core instead, add an untracked `.cargo/config.toml` that patches
the git source to that path; CI always builds the real git dependency.

The release build is a single 9.4 MB binary. TLS is `rustls`, so there is no
OpenSSL to install and no system TLS stack to agree with; there is no server, no
daemon, and nothing to install beside the executable.

CI runs on Linux, macOS and Windows. Windows is not incidental — a CRLF file
losing its line endings on every edit is the kind of bug that only a Windows
run finds, and this project was developed on it.

## Project layout

```
crates/picogent/   the product: the `picogent` binary, and the terminal
                   interface and headless commands it contains
```

The core is not in this repository. `neurust`, `neurust-tools` and
`neurust-store` live at
[github.com/SurenaSKQ/neurust](https://github.com/SurenaSKQ/neurust), and
`Cargo.lock` records the commit Picogent builds against.

There is one binary. `picogent` with no arguments opens the terminal interface;
`picogent run "..."` is headless. They are the same program, wired the same way.

The engine does not know its own name. The product tells it — the name, the
version, and where its files go — and a test fails the build if the engine
names a product, reads a product's environment variables, or looks for a
product's configuration files. Two hosts in one process get two identities:
two user agents, two sets of paths, two temporary directories.

The engine also does not know which tools exist. The built-in set is a
separate crate, so a host that wants an agent that talks to its own service
takes neither the toolbox nor anything that can touch the disk.

The engine also does not know how to store anything. It persists through four
traits — the log, the read model, the prompt queue, and its own small state —
and a test fails the build if it names a store. A consumer of the engine
compiles no SQLite, and a host that wants no persistence at all can use the
in-memory implementation the engine carries.

There is **no `unsafe`** anywhere in either repository and CI enforces that, along
with `clippy -D warnings`, `rustfmt`, and a declared minimum supported Rust version
that is actually tested rather than merely declared.

## What this release guarantees

From 1.0.0 the SQLite schema and the configuration keys are stable: existing
keys keep working and keep their names, and migrations are only ever appended.
New keys and new migrations may be added. [`CHANGELOG.md`](./CHANGELOG.md) says
exactly what is and is not covered, including the parts no test can enforce.

## Documents

This index covers the repository's root-level documents and links to the
package-specific README. The docs-index check verifies that each root document
is listed and that the README's links resolve.

- [`crates/picogent/README.md`](./crates/picogent/README.md) — package-specific
  installation and usage.
  product into a portable crate, and the one phase that remains.
  the `neurust` crates, and Picogent became their first consumer.
  every finding.
  against the reference implementation, retained as a historical snapshot.
- [`CHANGELOG.md`](./CHANGELOG.md) — what changed in each release.

## What this release is not

Honest about the gaps, because a `1.0` label on a project that overstates itself
is worse than a `0.9`:

- **No plugin system.** The seam is documented on `registry.rs` and nothing
  pretends otherwise. We shipped and then deleted a hollow version of this rather
  than keep an API surface that did nothing.
- **No LSP.** Diagnostics would be the single largest quality win available and
  they are not here.
- **One user model.** Local, single-process. No sharing, no sync.

## Licence

MIT. See [`LICENSE`](./LICENSE).
