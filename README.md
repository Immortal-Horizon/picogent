# Zij Agent

Zij Agent is a local coding agent written in Rust. It provides an interactive
terminal UI and headless commands, with durable sessions managed by a local
daemon.

## Quick start

```sh
cargo install --path crates/zij
zij
```

Set a provider credential and model using the
[Zij Agent website](https://immortal-horizon.github.io/zij/).
Run `zij run "Explain this project"` for a headless run, and `zij --help` for
the command list.

The website contains the terminal, configuration, project context, tools,
sessions, scheduled tasks, integrations, security, daemon deployment,
development, and schema guides. The Rust engine and storage interfaces are also
available separately in [Neurust](https://github.com/Immortal-Horizon/neurust).
