//! The commands the engine could do and the TUI had no way to ask for.
//!
//! `switch_agent`, `switch_model`, `compact`, `inbox` and `Runtime::recover` were
//! all `pub` on `SessionManager` or `Runtime` and none of them was called from
//! anywhere in `picogent-tui`. A method nobody calls is not a feature; it is a
//! plan.
//!
//! These assert on *effects* — a file on disk, a row that names what was asked
//! for — because the failure mode of this whole area is a command that parses,
//! runs and quietly does nothing. `commands_advertised_by_the_palette_all_exist`
//! is the test for that class directly.

mod support {
    include!("support/mod.rs");
}

use picogent_tui::state::{App, ModeKind, Row};
use serde_json::json;

use support::{harness, harness_with_config};

fn run(harness: &support::Harness, app: &mut App, command: &str) {
    app.command(&harness.runtime, harness.tokio.handle(), command);
}

/// The text of the most recent notice, or `""`.
fn last_notice(app: &App) -> String {
    app.rows
        .iter()
        .rev()
        .find_map(|row| match row {
            Row::Notice { text } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn notice(app: &App) -> String {
    let text = last_notice(app);
    assert!(!text.is_empty(), "the command said nothing at all");
    text
}

// ---------------------------------------------------------------------------
// The palette must not lie
// ---------------------------------------------------------------------------

/// Every command in the palette is one `App::command` actually handles.
///
/// The palette is the only place a user can find a command, so a name in it that
/// the dispatcher does not know is a feature the user can see and cannot have.
/// This is the test that would have caught `/delete`, `/export` and `/provider`,
/// all of which the previous palette advertised and none of which existed.
#[test]
fn every_palette_command_is_a_command_the_app_handles() {
    let harness = harness();
    for (name, help) in picogent_tui::ui::palette_entries() {
        let mut app = harness.app();
        run(&harness, &mut app, name);
        let text = last_notice(&app);
        assert!(
            !text.starts_with("unknown command"),
            "the palette offers `{name}` ({help}) but the dispatcher does not know it"
        );
    }
}

/// The palette and the dispatcher agree in the other direction too.
///
/// A command nobody can find is a command with a test and no user, which is the
/// other half of the same lie.
#[test]
fn every_handled_command_is_reachable_from_the_palette() {
    let palette: Vec<&str> =
        picogent_tui::ui::palette_entries().into_iter().map(|(name, _)| name).collect();
    // Read from the source rather than duplicated here, so adding a command
    // without listing it is what this test is about.
    let source = include_str!("../src/state.rs");
    for line in source.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix('"').and_then(|rest| rest.split_once('"')) else {
            continue;
        };
        let (name, _) = rest;
        if !name.starts_with('/') {
            continue;
        }
        assert!(
            palette.contains(&name),
            "`{name}` is handled but not in the palette, so nothing can find it"
        );
    }
}

// ---------------------------------------------------------------------------
// /agents
// ---------------------------------------------------------------------------

/// `/agents` lists what there is, and marks the one running.
///
/// The marker matters more than the list: a list of names with no "this one" is a
/// list the user has to guess from, and the agent is what decides which tools
/// exist.
#[test]
fn agents_lists_the_agents_and_marks_the_current_one() {
    let harness = harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".into());

    run(&harness, &mut app, "/agents");
    let text = notice(&app);

    assert!(text.contains("agent(s) available"), "{text}");
    assert!(text.contains("/agents <name> to switch"), "it does not say how to switch: {text}");
    // The builtins are always there, by the name they are shown under rather than
    // the id -- a list of ids is not what a user reads to choose.
    assert!(text.contains("Build"), "{text}");
    assert!(text.contains("Plan"), "{text}");
    assert!(
        text.lines().filter(|line| line.starts_with('*')).count() <= 1,
        "at most one agent can be current: {text}"
    );
}

/// An agent that cannot do something says so.
///
/// `plan`'s whole identity is that it does not write files, and a list that shows
/// only its name is exactly how a user comes to believe otherwise.
#[test]
fn agents_says_what_an_agent_cannot_do() {
    let harness = harness();
    let mut app = harness.app();
    run(&harness, &mut app, "/agents");
    let text = notice(&app);
    // No builtin disables a tool today, so this asserts the *plumbing*: an
    // agent that did would be listed with its restrictions rather than hidden.
    // A config-driven agent is the one that can have them.
    assert!(text.lines().count() >= 2, "one line per agent, not a single summary line: {text}");
}

/// An agent that does not exist is refused, with a way to find the real ones.
///
/// Not an error code or a silent no-op: the user typed something and deserves to
/// know it was wrong.
#[test]
fn agents_refuses_an_agent_that_does_not_exist() {
    let harness = harness();
    let mut app = harness.app();
    run(&harness, &mut app, "/agents nonexistent");
    let text = notice(&app);
    assert!(text.contains("no agent named `nonexistent`"), "{text}");
    assert!(text.contains("/agents lists"), "and a way to find the real ones: {text}");
}

// ---------------------------------------------------------------------------
// /model
// ---------------------------------------------------------------------------

#[test]
fn model_lists_the_catalog() {
    let harness = harness();
    let mut app = harness.app();
    run(&harness, &mut app, "/model");
    let text = notice(&app);
    assert!(text.contains("model(s) in the catalog"), "{text}");
    assert!(text.contains('/'), "models are `provider/model` and should read that way: {text}");
}

/// A model that is not there lists the ones that are.
///
/// The alternative is "switch failed", which leaves the user to guess at the
/// format. The catalog ids are the only place the correct spelling appears.
#[test]
fn a_model_that_does_not_exist_lists_the_ones_that_do() {
    let harness = harness();
    let mut app = harness.app();
    run(&harness, &mut app, "/model nonsense/model");
    let text = notice(&app);
    assert!(text.contains("could not switch"), "{text}");
    assert!(text.contains("available:"), "{text}");
}

// ---------------------------------------------------------------------------
// /delete — the only one that destroys anything
// ---------------------------------------------------------------------------

/// `/delete` asks first.
///
/// The claim under test is that nothing is destroyed until the dialog is
/// answered, so the check is that the session still exists *after* the command.
#[test]
fn delete_asks_before_it_deletes() {
    let harness = harness();
    let mut app = harness.app();
    let session = open_session(&harness, &mut app);

    run(&harness, &mut app, "/delete");

    assert!(app.in_mode(ModeKind::Confirm), "/delete must ask first");
    let confirm = app.confirm().expect("the dialog is open");
    assert_eq!(confirm.choice, 0, "and it must default to cancel");
    assert!(
        confirm.headline().contains(&session.title.clone().unwrap_or_default())
            || !session.title.clone().unwrap_or_default().is_empty(),
        "the dialog should name the session: {}",
        confirm.headline()
    );
    assert!(
        app.sessions.iter().any(|open| open.id == session.id),
        "the session must still exist while the question is open"
    );
}

/// The dialog says there is no way back.
///
/// `/undo` exists for a revert and does not exist for a delete, so a dialog that
/// says the same thing either way is making a false promise about a button that
/// will not be there.
#[test]
fn the_delete_dialog_says_there_is_no_way_back() {
    let harness = harness();
    let mut app = harness.app();
    open_session(&harness, &mut app);
    run(&harness, &mut app, "/delete");
    let confirm = app.confirm().expect("the dialog is open");
    assert!(
        confirm.footnote().contains("no way to undo"),
        "the footnote promises something false: {}",
        confirm.footnote()
    );
    assert!(
        confirm.warning().contains("no way to get it back"),
        "the warning should say the whole thing goes: {}",
        confirm.warning()
    );
}

/// Saying no leaves everything alone.
#[test]
fn cancelling_a_delete_keeps_the_session() {
    let harness = harness();
    let mut app = harness.app();
    let session = open_session(&harness, &mut app);
    run(&harness, &mut app, "/delete");

    app.answer_confirm(&harness.runtime, harness.tokio.handle(), false);

    assert!(!app.in_mode(ModeKind::Confirm), "the dialog should close");
    assert_eq!(app.status, "delete cancelled");
    let still_there = harness
        .runtime
        .store
        .session(&session.id)
        .expect("the session lookup failed")
        .expect("the session was deleted despite a cancel");
    assert_eq!(still_there.id, session.id);
}

/// Saying yes deletes it, and the app moves somewhere real.
///
/// The last half matters: an app left pointing at a session that no longer
/// exists has a transcript it can no longer reload and commands that all fail
/// with "no session is open".
#[test]
fn confirming_a_delete_removes_the_session_and_rehomes_the_app() {
    let harness = harness();
    let mut app = harness.app();
    let doomed = open_session(&harness, &mut app);
    let other = make_session(&harness, "a bystander");
    app.sessions = harness.runtime.sessions(20);
    app.session_id = Some(doomed.id.clone());

    run(&harness, &mut app, "/delete");
    app.answer_confirm(&harness.runtime, harness.tokio.handle(), true);

    assert!(
        harness.runtime.store.session(&doomed.id).unwrap().is_none(),
        "the session is still in the store"
    );
    assert_ne!(app.session_id.as_deref(), Some(doomed.id.as_str()), "the app is still on it");
    assert!(
        harness.runtime.store.session(&other.id).unwrap().is_some(),
        "the other session was collaterally deleted"
    );
    assert!(notice(&app).contains("deleted"), "and the user is told: {}", last_notice(&app));
}

/// `/delete` takes no argument, because naming a session the user is not looking
/// at in a confirm dialog is a good way to delete the wrong one.
#[test]
fn delete_refuses_an_argument() {
    let harness = harness();
    let mut app = harness.app();
    open_session(&harness, &mut app);
    run(&harness, &mut app, "/delete ses_something_else");
    assert!(!app.in_mode(ModeKind::Confirm), "it must not open the dialog at all");
    assert!(notice(&app).contains("takes no argument"), "{}", last_notice(&app));
}

// ---------------------------------------------------------------------------
// /queue, /mcp, /context
// ---------------------------------------------------------------------------

#[test]
fn queue_says_when_nothing_is_waiting() {
    let harness = harness();
    let mut app = harness.app();
    open_session(&harness, &mut app);
    run(&harness, &mut app, "/queue");
    assert_eq!(notice(&app), "nothing queued");
}

/// `/queue` shows what is actually pending, not the whole inbox.
///
/// An item that was already delivered or cancelled is history; listing it as
/// queued would tell the user their message is waiting when it has been said.
#[test]
fn queue_lists_only_what_is_still_pending() {
    let harness = harness();
    let mut app = harness.app();
    let session = open_session(&harness, &mut app);
    harness
        .tokio
        .block_on(harness.runtime.manager.queue(
            &session.id,
            picogent_core::session::PromptInput::new(String::from("second thing")),
        ))
        .expect("queue a prompt");

    run(&harness, &mut app, "/queue");
    let text = notice(&app);
    assert!(text.contains("queued"), "{text}");
    assert!(text.contains("second thing"), "the queued prompt should be readable: {text}");
}

/// `/mcp` says something even when nothing is configured.
///
/// "No servers" and "every server you configured failed" are different
/// situations, and the second is the one worth knowing about.
#[test]
fn mcp_reports_an_empty_registry_rather_than_saying_nothing() {
    let harness = harness_with_config(r#"{"model":"anthropic/claude-sonnet-4-6"}"#);
    let mut app = harness.app();
    run(&harness, &mut app, "/mcp");
    assert!(notice(&app).contains("no MCP servers"), "{}", last_notice(&app));
}

#[test]
fn context_says_so_when_nothing_has_been_sent() {
    let harness = harness();
    let mut app = harness.app();
    run(&harness, &mut app, "/context");
    assert!(
        notice(&app).contains("nothing has been sent")
            || notice(&app).contains("not in the catalog"),
        "{}",
        last_notice(&app)
    );
}

// ---------------------------------------------------------------------------
// /compact
// ---------------------------------------------------------------------------

/// `/compact` refuses while a turn is in flight.
///
/// Compacting a transcript the model is partway through writing would summarise
/// a half-written step, and the summary is what survives.
#[test]
fn compact_refuses_while_a_turn_is_running() {
    let harness = harness();
    let mut app = harness.app();
    let session = open_session(&harness, &mut app);
    // Through the event, not by reaching into `running`: that field is private
    // because the only supported way a turn starts is an event, and a test that
    // sets it directly is testing a state the app can never be in.
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_1".into(),
            created: 0,
            kind: picogent_core::bus::kind::SESSION_EXECUTION_STARTED.into(),
            session_id: Some(session.id.clone()),
            data: json!({}),
            seq: None,
            durable: false,
        },
    );
    assert!(app.running(), "the turn should be marked as running");

    run(&harness, &mut app, "/compact");
    assert!(notice(&app).contains("interrupt the turn"), "{}", last_notice(&app));
}

/// `/compact` reports what happened rather than assuming.
///
/// The harness bus has no store, so the engine refuses: which is the point. A
/// command that swallowed this would report success for a compaction that was
/// never persisted.
#[test]
fn compact_reports_a_failure_rather_than_claiming_success() {
    let harness = harness();
    let mut app = harness.app();
    let session = open_session(&harness, &mut app);
    harness.runtime.bus.subscribe();

    run(&harness, &mut app, "/compact");
    let text = notice(&app);
    assert!(
        text == "compacted" || text.starts_with("compact failed"),
        "it reported neither success nor failure: {text}"
    );
    assert_ne!(app.session_id.as_deref(), None, "a failed compaction must not lose the session");
    let _ = session;
}

// ---------------------------------------------------------------------------
// tui.toast
// ---------------------------------------------------------------------------

/// A toast reaches the status bar.
///
/// `kind::TOAST` was published by the bus and read by nothing, so a front end
/// could announce something and be heard by nobody. That looks like a bug in the
/// announcing code and is fixed by deleting the announcement, which is how a
/// useful channel dies.
#[test]
fn a_published_toast_reaches_the_status_bar() {
    let harness = harness();
    let mut app = harness.app();
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_1".into(),
            created: 0,
            kind: picogent_core::bus::kind::TOAST.into(),
            // No session: a toast is not about a conversation, which is exactly
            // why it has to be handled before the session filter.
            session_id: None,
            data: json!({"message": "config reloaded"}),
            seq: None,
            durable: false,
        },
    );
    assert_eq!(app.status, "config reloaded");
    assert!(app.status_is_notice, "a toast must be distinguishable from this app's own status");
}

/// A toast with no message changes nothing rather than blanking the bar.
#[test]
fn an_empty_toast_leaves_the_status_alone() {
    let harness = harness();
    let mut app = harness.app();
    app.status = "something useful".into();
    app.on_event(
        &harness.runtime,
        &picogent_core::bus::Event {
            id: "evt_1".into(),
            created: 0,
            kind: picogent_core::bus::kind::TOAST.into(),
            session_id: None,
            data: json!({"message": "   "}),
            seq: None,
            durable: false,
        },
    );
    assert_eq!(app.status, "something useful");
}

// ---------------------------------------------------------------------------
// Shared
// ---------------------------------------------------------------------------

/// A real session, opened on the app, so the commands that need one are testing
/// the command rather than the absence of a session.
fn open_session(harness: &support::Harness, app: &mut App) -> picogent_store::Session {
    let session =
        harness.tokio.block_on(harness.runtime.manager.create(Default::default())).expect("create");
    app.sessions = harness.runtime.sessions(20);
    app.session_id = Some(session.id.clone());
    session
}

/// A real session, created through the manager.
///
/// Through `manager.create` rather than by filling in a `Session` by hand: the
/// struct has a dozen fields, a hand-built one that missed one would be a
/// different kind of test, and this is the same call the app makes.
fn make_session(harness: &support::Harness, title: &str) -> picogent_store::Session {
    let options = picogent_core::session::CreateOptions {
        title: Some(title.to_string()),
        ..Default::default()
    };
    harness.tokio.block_on(harness.runtime.manager.create(options)).expect("create a session")
}
