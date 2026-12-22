# Picogent

Picogent is a local coding agent with an interactive terminal interface and
headless commands. It supports Anthropic, OpenAI, and Gemini providers, records
sessions in SQLite, and includes file editing, shell, skills,
and MCP tool support.

This is the product crate. It uses the [`neurust`](https://crates.io/crates/neurust),
[`neurust-tools`](https://crates.io/crates/neurust-tools) and
[`neurust-store`](https://crates.io/crates/neurust-store) crates.

## Install

From a Picogent checkout:

```sh
cargo install --path crates/picogent --bin picogent
```

On Linux, build and install the static musl proxy helper alongside Picogent:

```sh
rustup target add x86_64-unknown-linux-musl
cargo install --path crates/picogent --bin picogent-sandbox-proxy --target x86_64-unknown-linux-musl
```

Set the API key for your provider (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or
`GEMINI_API_KEY`), configure a model in `picogent.toml`, then start the terminal
interface with:

```sh
picogent
```

## Run headlessly

```sh
picogent run "Explain this codebase"
picogent run --continue "Continue the previous task"
picogent run --format json "Summarize the latest changes"
```

Headless runs deny permission requests by default. Use `--auto` to automatically
approve requests, or `--yolo` to skip permission checks.

## Sessions and skills

Use `picogent sessions`, `picogent session <id>`, and `picogent replay <id>` to
inspect saved work. In the terminal interface, `/skills` opens the discovered
skill picker. You can also refer to a skill by its `@name` in a prompt.

## Command tools

Picogent can expose fixed executable-backed tools from the host extension
namespace. Add one `[[extensions.picogent.command_tools]]` table per tool to
`picogent.toml`:

```toml
[[extensions.picogent.command_tools]]
id = "issue_lookup"
description = "Look up an issue by its identifier"
executable = "/usr/local/bin/issue-lookup"
args = ["--json"]
input_schema = { type = "object", properties = { id = { type = "string" } }, required = ["id"], additionalProperties = false }
destinations = [{ host = "issues.example.com", port = 443 }]
```

The tool is named `command_issue_lookup`. Picogent appends the call input as
one JSON argv value after the fixed `args`; the executable must parse that
value. Calls are validated against `input_schema` before dispatch; inline
`$defs` are supported, while external `$ref` retrieval is disabled. The
executable path must be absolute and resolve to a file. Calls use
the structured shell worker, so shell syntax is not involved. Normal tool
permissions, command grants, workspace boundaries, resource ceilings, and the
selected sandbox mode still apply. Network destinations are optional and are
admitted under the active session or task policy. Reload the workspace config
to add, change, or remove command tools.

The [github workspace README](https://github.com/Immortal-Horizon/picogent/blob/master/README.md)
has the architecture overview and links to the project documentation.

## Extension bundles

Local extension bundle directories and `.tar.gz`/`.tgz` archives can be checked
before installation. Git remotes can also be installed at an exact full commit
ID. Git transport uses the invoking user's configured SSH agent or HTTPS
credential helper; terminal prompts are disabled. `install`, `list`, and `remove` manage the per-user bundle
store under Picogent's data directory by default. Pass `--local` to use the
selected workspace's `.picogent/extensions` store. Installation copies
validated files but does not activate tools or runtime resources:

```sh
picogent extensions validate ./review-kit
picogent extensions install ./review-kit.tar.gz
picogent extensions install https://example.com/review-kit.git --commit 0123456789012345678901234567890123456789
picogent extensions list
picogent extensions enable review-kit
picogent extensions disable review-kit
picogent config --reload
picogent extensions remove review-kit
picogent extensions install ./review-kit --local
picogent extensions list --local
```

Installed bundles remain disabled until explicitly enabled. Enable and disable
changes are applied when the workspace configuration is reloaded. User-scoped
bundles are the default; `--local` selects the current workspace's
`.picogent/extensions` store. Bundled agents, skills, commands, and command
tools are prefixed with the bundle ID to avoid collisions. Git source URLs and
their exact commit pins are retained in store metadata and shown by `list` and
`show`; removing the bundle removes that provenance record too.
Run `picogent config --reload` to activate changes in the current workspace.

The bundle root contains `picogent-extension.toml`. Resource paths are relative
to that directory and point to Markdown agents, skills, and commands, or TOML
command-tool declarations:

```toml
schema_version = 1
id = "review-kit"
version = "1.0.0"
description = "Code review helpers"
agents = ["agents/reviewer.md"]
skills = ["skills/review/SKILL.md"]
commands = ["commands/review.md"]
command_tools = ["tools/issue_lookup.toml"]
```

Validation rejects unknown manifest keys, paths that escape the bundle,
symlinked members, repeated member paths, unsupported file types, and bundles
over the current size limits. The manifest schema version is independent of
the bundle version; omitted versions are treated as schema version 1 for
backward compatibility, and unsupported schema versions are rejected before
installation or activation. Activation also rejects materialized asset-name
collisions before the snapshot is accepted. Validation does not install the bundle or make
its resources active. It checks command-tool TOML syntax and member types; the
runtime still applies its normal tool schema and executable checks when those
tools are activated. Install refuses to overwrite an existing extension ID;
remove accepts only a valid installed bundle. Archive extraction rejects links, special files, extra
files, and directories that do not contain declared members; it does not apply
archive ownership or permission bits.
