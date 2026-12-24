# Zij Agent

Zij Agent is a local coding agent with an interactive terminal interface and
headless commands. It supports Anthropic, OpenAI, and Gemini providers, records
sessions in SQLite, and includes file editing, shell, skills,
and MCP tool support.

This is the product crate. Neurust supplies the host-neutral agent SDK and
storage interfaces. Zij Agent's product tools and worker implementations live
in the workspace's `zij-tools` crate.

## Install

From a Zij Agent checkout:

```sh
cargo install --path crates/zij --bin zij
```

On Linux, build and install the static musl proxy helper alongside Zij Agent:

```sh
rustup target add x86_64-unknown-linux-musl
cargo install --path crates/zij --bin zij-sandbox-proxy --target x86_64-unknown-linux-musl
```

Set the API key for your provider (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or
`GEMINI_API_KEY`), configure a model in `zij.toml`, then start the terminal
interface with:

```sh
zij
```

## Run headlessly

```sh
zij run "Explain this codebase"
zij run --continue "Continue the previous task"
zij run --format json "Summarize the latest changes"
```

Headless runs deny permission requests by default. Use `--auto` to automatically
approve requests, or `--yolo` to skip permission checks.

## Sessions and skills

Use `zij sessions`, `zij session <id>`, and `zij replay <id>` to
inspect saved work. In the terminal interface, `/skills` opens the discovered
skill picker. You can also refer to a skill by its `@name` in a prompt.

The [github workspace README](https://github.com/Immortal-Horizon/picogent/blob/master/README.md)
has the architecture overview and links to the project documentation.
