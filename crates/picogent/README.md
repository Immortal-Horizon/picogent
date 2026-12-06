# Picogent

Picogent is a local coding agent with an interactive terminal interface and
headless commands. It supports Anthropic, OpenAI, and Gemini providers, records
sessions in SQLite, and includes file editing, shell, browser rendering, skills,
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

The [github workspace README](https://github.com/Immortal-Horizon/picogent/blob/master/README.md)
has the architecture overview and links to the project documentation.
