//! The skill picker, and naming a skill in the composer.
//!
//! Lazy skill loading only works if there is a way to opt out of it. A model
//! that stops reaching for a skill it used to be handed for free would otherwise
//! be a silent regression with no way for the user to see it or correct it, so
//! `/skills` and `@name` exist to make the decision theirs.
//!
//! These assert on the composer and the picker rather than on the model call:
//! the turn cannot be driven here, and the failure mode worth catching is a
//! mention that never reaches the message.

mod support {
    include!("support/mod.rs");
}

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use picogent_tui::tui::state::{ModeKind, Row};

use support::harness_configured;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// Writes a skill the way a user would: a directory under `skills/`, holding a
/// `SKILL.md`.
fn write_skill(root: &std::path::Path, name: &str, description: &str, body: &str) {
    let directory = root.join("skills").join(name);
    std::fs::create_dir_all(&directory).expect("skill directory");
    std::fs::write(
        directory.join("SKILL.md"),
        format!("+++\ndescription = '{description}'\n+++\n\n{body}\n"),
    )
    .expect("SKILL.md");
}

/// A harness whose workspace already has skills on disk.
///
/// Seeded *before* the runtime is built, because skills are discovered at
/// startup — a test that wrote one afterwards would be asserting against a list
/// the runtime had already taken.
fn seeded() -> support::Harness {
    harness_configured(r#"model = 'anthropic/claude-sonnet-4-6'"#, |root| {
        write_skill(root, "release", "Cut a release", "Bump the version before tagging.");
        write_skill(root, "audit", "Audit a diff", "Read the diff before judging.");
    })
}

/// The picker opens and lists what is on disk.
#[test]
fn the_picker_lists_the_discovered_skills() {
    let harness = seeded();
    let mut app = harness.app();
    app.command(&harness.runtime, harness.tokio.handle(), "/skills");
    assert!(app.in_mode(ModeKind::Skills), "the picker did not open");
    assert_eq!(app.skills.len(), 2, "{:?}", app.skills);
    assert_eq!(app.chosen_skill().map(|skill| skill.name.as_str()), Some("audit"));
}

/// An empty workspace must say so rather than opening a picker with nothing in
/// it — a mode whose arrows do nothing is worse than a sentence.
#[test]
fn no_skills_says_so_instead_of_opening_an_empty_picker() {
    let harness = support::harness();
    let mut app = harness.app();
    app.command(&harness.runtime, harness.tokio.handle(), "/skills");
    assert!(!app.in_mode(ModeKind::Skills), "an empty picker should not open");
    let notice = app
        .rows
        .iter()
        .rev()
        .find_map(|row| match row {
            Row::Notice { text } => Some(text.clone()),
            _ => None,
        })
        .expect("it must say why");
    assert!(notice.contains("no skills"), "{notice}");
    assert!(notice.contains("/reload"), "and how to add one: {notice}");
}

/// The arrows move, and stop at the ends rather than wrapping.
#[test]
fn the_selection_moves_and_clamps() {
    let harness = seeded();
    let mut app = harness.app();
    app.command(&harness.runtime, harness.tokio.handle(), "/skills");

    app.move_skill(-1);
    assert_eq!(app.skill_index, 0, "moving up at the top must not wrap");
    app.move_skill(1);
    assert_eq!(app.skill_index, 1);
    app.move_skill(1);
    assert_eq!(app.skill_index, 1, "moving down at the end must not wrap");
}

/// `Enter` names the skill in the composer and closes.
#[test]
fn enter_names_the_skill_in_the_composer() {
    let harness = seeded();
    let mut app = harness.app();
    app.command(&harness.runtime, harness.tokio.handle(), "/skills");
    app.move_skill(1);
    app.use_skill();

    assert!(!app.in_mode(ModeKind::Skills), "the picker should close on Enter");
    assert_eq!(app.composer, "@release", "the mention is what the user sees");
}

/// A mention inserted mid-sentence needs a space before it, or it becomes part of
/// the previous word and matches nothing.
#[test]
fn a_mention_is_spaced_off_the_previous_word() {
    let harness = seeded();
    let mut app = harness.app();
    app.composer = "ship it".to_string();
    app.command(&harness.runtime, harness.tokio.handle(), "/skills");
    app.move_skill(1);
    app.use_skill();
    assert_eq!(app.composer, "ship it @release");
}

/// Two skills in a row compose rather than concatenating.
#[test]
fn naming_twice_keeps_both_mentions() {
    let harness = seeded();
    let mut app = harness.app();
    for _ in 0..2 {
        app.command(&harness.runtime, harness.tokio.handle(), "/skills");
        app.move_skill(1);
        app.use_skill();
    }
    assert_eq!(app.composer, "@release @release");
}

/// The keys are wired the way the picker says they are.
#[test]
fn the_picker_keys_move_select_and_close() {
    let harness = seeded();
    let mut app = harness.app();
    app.command(&harness.runtime, harness.tokio.handle(), "/skills");

    picogent_tui::tui::loop_::handle_key(
        &mut app,
        &harness.runtime,
        harness.tokio.handle(),
        key(KeyCode::Down),
    );
    assert_eq!(app.skill_index, 1);
    picogent_tui::tui::loop_::handle_key(
        &mut app,
        &harness.runtime,
        harness.tokio.handle(),
        key(KeyCode::Up),
    );
    assert_eq!(app.skill_index, 0);

    picogent_tui::tui::loop_::handle_key(
        &mut app,
        &harness.runtime,
        harness.tokio.handle(),
        key(KeyCode::Enter),
    );
    assert_eq!(app.composer, "@audit");
    assert!(!app.in_mode(ModeKind::Skills));

    // `Esc` backs out without naming anything.
    app.command(&harness.runtime, harness.tokio.handle(), "/skills");
    picogent_tui::tui::loop_::handle_key(
        &mut app,
        &harness.runtime,
        harness.tokio.handle(),
        key(KeyCode::Esc),
    );
    assert!(!app.in_mode(ModeKind::Skills));
    assert_eq!(app.composer, "@audit", "backing out must not touch the composer");
}

/// A keystroke meant to dismiss the picker must not land in the composer behind
/// it. This is the failure the `Mode` enum exists to make unrepresentable.
#[test]
fn typing_while_the_picker_is_open_does_not_reach_the_composer() {
    let harness = seeded();
    let mut app = harness.app();
    app.command(&harness.runtime, harness.tokio.handle(), "/skills");
    for code in [KeyCode::Char('x'), KeyCode::Backspace, KeyCode::Char('z')] {
        picogent_tui::tui::loop_::handle_key(
            &mut app,
            &harness.runtime,
            harness.tokio.handle(),
            key(code),
        );
    }
    assert_eq!(app.composer, "", "a letter reached the composer behind the picker");
}

/// A skill written after startup appears after `/reload`, without a restart.
///
/// Skills are discovered once at startup, and a user who just wrote a `SKILL.md`
/// should not have to quit to use it.
#[test]
fn a_skill_written_while_running_appears_after_reload() {
    let harness = support::harness();
    let mut app = harness.app();
    app.command(&harness.runtime, harness.tokio.handle(), "/skills");
    assert!(!app.in_mode(ModeKind::Skills), "nothing to pick yet");

    write_skill(&harness.runtime.cwd, "release", "Cut a release", "Tag it.");
    harness
        .tokio
        .block_on(harness.runtime.workspace_client().reload())
        .expect("reload workspace through daemon");
    harness.tokio.block_on(harness.runtime.refresh()).expect("refresh UI workspace view");

    app.command(&harness.runtime, harness.tokio.handle(), "/skills");
    assert!(app.in_mode(ModeKind::Skills), "the new skill should be listed");
    assert_eq!(app.chosen_skill().map(|skill| skill.name.as_str()), Some("release"));
}

/// The tool the model uses is registered when there are skills, and gone when
/// there are none.
///
/// A `skill` tool with an empty catalog is a tool whose every call fails with
/// "no skill named"; a missing one is a tool the model simply does not have.
#[test]
fn the_skill_tool_follows_the_discovered_set() {
    let harness = seeded();
    assert!(
        harness.engine.tools.scope().get("skill").is_some(),
        "a workspace with skills must offer the tool"
    );

    let empty = support::harness();
    assert!(
        empty.engine.tools.scope().get("skill").is_none(),
        "a workspace with no skills must not advertise the tool"
    );
}

/// A skill deleted on disk stops being offered after `/reload`.
///
/// Overwriting the tool with a fresh empty list is not enough: the catalog the
/// model sees comes from the tool, so a stale entry would keep calling a skill
/// that is gone.
#[test]
fn a_deleted_skill_stops_being_offered() {
    let harness = seeded();
    assert!(harness.engine.tools.scope().get("skill").is_some());

    std::fs::remove_dir_all(harness.runtime.cwd.join("skills")).expect("remove");
    harness.tokio.block_on(harness.engine.reload()).expect("reload");

    assert!(
        harness.engine.tools.scope().get("skill").is_none(),
        "a tool whose whole catalog was deleted is a tool that only fails"
    );
}
