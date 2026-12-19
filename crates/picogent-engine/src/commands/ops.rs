//! `picogent fork`, `revert`, `rename`, `stats` and `tasks`.
//!
//! Each of these prints what it *did*, not what it was asked to do. A command
//! that reports "reverted" while nothing changed is indistinguishable from one
//! that worked, and the user has no other way to find out which they got.

use crate::cli::Format;
use crate::runtime::Runtime;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Deserialize, Serialize)]
pub struct UsageReport {
    pub scope: String,
    pub from: i64,
    pub to: i64,
    pub sessions: u64,
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cost: f64,
    pub by_model: Vec<UsageRow>,
    pub by_day: Vec<UsageRow>,
}

#[derive(Deserialize, Serialize)]
pub struct UsageRow {
    pub key: String,
    pub messages: u64,
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cost: f64,
}

impl UsageReport {
    fn is_empty(&self) -> bool {
        self.input == 0 && self.output == 0 && self.reasoning == 0 && self.cost == 0.0
    }
}

pub async fn fork(runtime: &Runtime, id: &str, at: Option<&str>) -> Result<(), String> {
    fork_through_daemon(&runtime.cwd, id, at).await
}

/// Forks a session through the per-user daemon.
pub async fn fork_through_daemon(
    workspace: &Path,
    id: &str,
    at: Option<&str>,
) -> Result<(), String> {
    let value =
        crate::daemon::mutate_session(workspace, id, "fork", serde_json::json!({"at": at})).await?;
    let fork: neurust_store::Session =
        serde_json::from_value(value).map_err(|error| format!("invalid fork response: {error}"))?;
    println!("{}", fork.id);
    Ok(())
}

pub async fn revert(runtime: &Runtime, id: &str, from: Option<&str>) -> Result<(), String> {
    revert_through_daemon(&runtime.cwd, id, from).await
}

/// Reverts a session through the per-user daemon.
pub async fn revert_through_daemon(
    workspace: &Path,
    id: &str,
    from: Option<&str>,
) -> Result<(), String> {
    let value =
        crate::daemon::mutate_session(workspace, id, "revert", serde_json::json!({"from": from}))
            .await?;
    let report: neurust::session::RevertReport = serde_json::from_value(value)
        .map_err(|error| format!("invalid revert response: {error}"))?;
    print_revert_report(&report);
    Ok(())
}

fn print_revert_report(report: &neurust::session::RevertReport) {
    match &report.at {
        Some(from) => println!(
            "reverted {} from {from}: {} message(s) and {} part(s) removed",
            report.session, report.removed_messages, report.removed_parts
        ),
        None => println!(
            "emptied {}: {} message(s) and {} part(s) removed",
            report.session, report.removed_messages, report.removed_parts
        ),
    }
    if report.pending_prompts > 0 {
        println!(
            "{} prompt(s) still waiting were composed for the removed transcript; \
             they will run as written",
            report.pending_prompts
        );
    }
    if report.undoable {
        println!(
            "this can be taken back with `picogent undo {}` until something else is sent",
            report.session
        );
    } else {
        println!(
            "warning: once you send anything else, this cannot be taken back — \
             right now you can still run `picogent undo {}`",
            report.session
        );
    }
}

/// Takes back the last revert.
///
/// The refusal message names *why* it cannot, because "nothing to undo" after a
/// revert you just did looks like a broken command rather than a closed window.
pub async fn undo(runtime: &Runtime, id: &str) -> Result<(), String> {
    undo_through_daemon(&runtime.cwd, id).await
}

/// Undoes a session revert through the per-user daemon.
pub async fn undo_through_daemon(workspace: &Path, id: &str) -> Result<(), String> {
    let value =
        crate::daemon::mutate_session(workspace, id, "undo_revert", serde_json::Value::Null)
            .await?;
    let report: neurust::session::UndoReport =
        serde_json::from_value(value).map_err(|error| format!("invalid undo response: {error}"))?;
    println!(
        "restored {} message(s) and {} part(s) back in {}",
        report.restored_messages, report.restored_parts, report.session
    );
    Ok(())
}

pub async fn rename(runtime: &Runtime, id: &str, title: &str) -> Result<(), String> {
    rename_through_daemon(&runtime.cwd, id, title).await
}

/// Renames a session through the per-user daemon.
pub async fn rename_through_daemon(workspace: &Path, id: &str, title: &str) -> Result<(), String> {
    let value =
        crate::daemon::mutate_session(workspace, id, "rename", serde_json::json!({"title": title}))
            .await?;
    let session: neurust_store::Session = serde_json::from_value(value)
        .map_err(|error| format!("invalid rename response: {error}"))?;
    println!("{} · {}", session.id, session.title.as_deref().unwrap_or("(untitled)"));
    Ok(())
}

/// Token and cost accounting.
///
/// Per-model and per-day, because "what did this cost me" is not answerable
/// from a session total: a session has no day, and only remembers the last model
/// it used.
pub fn stats(runtime: &Runtime, days: u32, all: bool, format: Format) -> Result<(), String> {
    let project = if all { None } else { runtime.project_id().ok() };
    let report =
        runtime.store.usage_report(project.as_deref(), days).map_err(|err| err.to_string())?;

    let report: UsageReport =
        serde_json::from_value(serde_json::to_value(report).map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
    print_stats_report(&report, days, format)
}

pub fn print_stats_report(report: &UsageReport, days: u32, format: Format) -> Result<(), String> {
    if format == Format::Json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|err| err.to_string())?);
        return Ok(());
    }

    let window = if days == 0 { "all time".to_string() } else { format!("last {days} day(s)") };
    println!(
        "{} · {} session(s) · {} in · {} out · {} reasoning · {} cached · ${:.4}",
        report.scope,
        report.sessions,
        report.input,
        report.output,
        report.reasoning,
        report.cache_read,
        report.cost,
    );
    println!("window: {window}\n");

    if report.is_empty() {
        println!("nothing spent in this window");
        return Ok(());
    }

    if !report.by_model.is_empty() {
        println!("{:<34} {:>5} {:>9} {:>9} {:>10}", "MODEL", "MSGS", "INPUT", "OUTPUT", "COST");
        for row in &report.by_model {
            println!(
                "{:<34} {:>5} {:>9} {:>9} {:>10.4}",
                row.key, row.messages, row.input, row.output, row.cost
            );
        }
        println!();
    }

    if !report.by_day.is_empty() {
        println!("{:<12} {:>5} {:>9} {:>9} {:>10}", "DAY", "MSGS", "INPUT", "OUTPUT", "COST");
        for row in &report.by_day {
            println!(
                "{:<12} {:>5} {:>9} {:>9} {:>10.4}",
                row.key, row.messages, row.input, row.output, row.cost
            );
        }
    }
    Ok(())
}

/// The subagent sessions a session delegated to.
///
/// Kept reachable precisely because children are hidden from `picogent sessions`.
/// A delegation you cannot inspect is one you cannot trust, and the answer it
/// gave is a claim rather than a fact.
pub fn tasks(runtime: &Runtime, id: &str) -> Result<(), String> {
    let children = runtime.store.children_of(id).map_err(|err| err.to_string())?;
    print_tasks(id, &children)
}

pub fn print_tasks(id: &str, children: &[neurust_store::Session]) -> Result<(), String> {
    if children.is_empty() {
        println!("{id} has not delegated to any subagent");
        return Ok(());
    }
    println!("{:<28} {:<10} {:>7} {:>7} {:>9}  TASK", "ID", "AGENT", "IN", "OUT", "COST");
    for child in children {
        println!(
            "{:<28} {:<10} {:>7} {:>7} {:>9.4}  {}",
            child.id,
            child.agent_id.as_deref().unwrap_or("-"),
            child.tokens.input,
            child.tokens.output,
            child.cost,
            child.title.as_deref().unwrap_or("(untitled)"),
        );
    }
    let total: f64 = children.iter().map(|child| child.cost).sum();
    let tokens: u64 = children.iter().map(|child| child.tokens.input + child.tokens.output).sum();
    println!("\n{} subagent(s) · {tokens} tokens · ${total:.4}", children.len());
    Ok(())
}

pub fn print_delegations(
    id: &str,
    children: &[crate::daemon::DelegationSummary],
) -> Result<(), String> {
    if children.is_empty() {
        println!("{id} has not delegated to any subagent");
        return Ok(());
    }
    println!(
        "{:<12} {:<28} {:<10} {:>7} {:>7} {:>9}  TASK",
        "STATUS", "ID", "AGENT", "IN", "OUT", "COST"
    );
    for child in children {
        let session = &child.session;
        println!(
            "{:<12} {:<28} {:<10} {:>7} {:>7} {:>9.4}  {}",
            child.status.as_str(),
            session.id,
            session.agent_id.as_deref().unwrap_or("-"),
            session.tokens.input,
            session.tokens.output,
            session.cost,
            session.title.as_deref().unwrap_or("(untitled)"),
        );
    }
    let total: f64 = children.iter().map(|child| child.session.cost).sum();
    let tokens: u64 =
        children.iter().map(|child| child.session.tokens.input + child.session.tokens.output).sum();
    println!("\n{} subagent(s) · {tokens} tokens · ${total:.4}", children.len());
    Ok(())
}
