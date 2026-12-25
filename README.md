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
[getting started guide](https://immortal-horizon.github.io/zij/guide/).
Run `zij run "Explain this project"` for a headless run, and `zij --help` for
the command list.

The website contains the complete guides for configuration, project context,
tools, sessions, scheduled tasks, integrations, security, and development. The
Rust engine and storage interfaces are also available separately in
[Neurust](https://github.com/Immortal-Horizon/neurust).
