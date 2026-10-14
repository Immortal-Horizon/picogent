//! `picogent fork`, `revert`, `rename`, `stats` and `tasks`.
//!
//! Each of these prints what it *did*, not what it was asked to do. A command
//! that reports "reverted" while nothing changed is indistinguishable from one
//! that worked, and the user has no other way to find out which they got.

use crate::cli::Format;
use crate::runtime::Runtime;
use picogent_core::permission::Mode;

pub async fn fork(runtime: &Runtime, id: &str, at: Option<&str>) -> Result<(), String> {
    let manager = runtime.session_manager(Mode::DenyAll);
    // Nothing is prompted for and nothing is executed, so denying every
    // permission is the honest mode: this command cannot touch a tool.
    let fork = manager.fork(id, at).await.map_err(|err| err.to_string())?;
    println!("{}", fork.id);
    Ok(())
}

pub async fn revert(runtime: &Runtime, id: &str, from: Option<&str>) -> Result<(), String> {
    let manager = runtime.session_manager(Mode::DenyAll);
    let report = manager.revert(id, from).await.map_err(|err| err.to_string())?;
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
    // Queued prompts were written against the transcript that just went away.
    // They are kept, and saying so beats silently running them later against a
    // conversation they were not composed for.
    if report.pending_prompts > 0 {
        println!(
            "{} prompt(s) still waiting were composed for the removed transcript; \
             they will run as written",
            report.pending_prompts
        );
    }
    // Tell the user where they stand. A headless command cannot ask permission,
    // so the honest move is to state what just became irreversible.
    if report.undoable {
        println!(
            "this can be taken back with `picogent undo {}` until something else is sent",
            report.session
        );
    } else {
        // Not "this cannot be undone": right now it can. What is true is that the
        // *next* message closes the window, and a headless run cannot ask first.
        println!(
            "warning: once you send anything else, this cannot be taken back — \
             right now you can still run `picogent undo {}`",
            report.session
        );
    }
    Ok(())
}

/// Takes back the last revert.
///
/// The refusal message names *why* it cannot, because "nothing to undo" after a
/// revert you just did looks like a broken command rather than a closed window.
pub async fn undo(runtime: &Runtime, id: &str) -> Result<(), String> {
    let manager = runtime.session_manager(Mode::DenyAll);
    match manager.undoable_revert(id) {
        None => {
            return Err(format!(
                "nothing to undo in `{id}`: there is no revert to take back, or something has been \
                 sent since the last one"
            ));
        }
        Some(undoable) => println!(
            "about to restore {} message(s) and {} part(s) to {id}",
            undoable.removed_messages, undoable.removed_parts
        ),
    }
    let report = manager.undo_revert(id).await.map_err(|err| err.to_string())?;
    println!(
        "restored {id}: {} message(s) and {} part(s) back in the transcript",
        report.restored_messages, report.restored_parts
    );
    Ok(())
}

pub async fn rename(runtime: &Runtime, id: &str, title: &str) -> Result<(), String> {
    let manager = runtime.session_manager(Mode::DenyAll);
    let session = manager.rename(id, title).await.map_err(|err| err.to_string())?;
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
    if children.is_empty() {
        println!("{id} has not delegated to any subagent");
        return Ok(());
    }
    println!("{:<28} {:<10} {:>7} {:>7} {:>9}  {}", "ID", "AGENT", "IN", "OUT", "COST", "TASK");
    for child in &children {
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
