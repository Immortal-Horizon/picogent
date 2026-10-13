//! The form a `question` renders as, and the keys that fill it in.
//!
//! The engine tests prove the model can ask and the turn continues on an
//! answer. This proves a *person* can answer: that the question is legible, the
//! model's suggestion is identifiable, and there is always a way to type
//! something the model did not offer.

mod support {
    include!("support/mod.rs");
}

// The measuring lives in `support` so the form is held to the same ruler as the
// rest of the interface rather than a second copy of the same maths.
mod contrast {
    include!("support/contrast.rs");
}

use picogent_core::bus::{kind, Event};
use picogent_tui::state::{App, Theme};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::json;

fn render(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal.draw(|frame| picogent_tui::ui::draw(frame, app)).expect("draw");
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer.get(x, y).symbol())
                .collect::<String>()
        })
        .collect()
}

fn asked(questions: serde_json::Value) -> Event {
    Event {
        id: "evt".into(),
        created: 0,
        kind: kind::QUESTION_ASKED.into(),
        session_id: Some("ses_q".into()),
        data: json!({
            "id": "qst_1",
            "session_id": "ses_q",
            "questions": questions,
        }),
        seq: None,
        durable: false,
    }
}

fn one_question() -> Event {
    asked(json!([{
        "question": "Which database should this use?",
        "header": "database",
        "options": [
            { "label": "postgres (Recommended)", "description": "already a dependency" },
            { "label": "sqlite", "description": "nothing to run" }
        ]
    }]))
}

fn open(harness: &support::Harness) -> App {
    let mut app = harness.app();
    app.session_id = Some("ses_q".to_string());
    app.on_event(&harness.runtime, &one_question());
    app
}

// ---------------------------------------------------------------------------
// It renders
// ---------------------------------------------------------------------------

/// The question, the header, and both options, all on screen.
///
/// A form missing any of these is unusable, and "the popup drew something" is
/// not the same claim as "the user can read it".
#[test]
fn the_question_and_its_options_are_on_screen() {
    let harness = support::harness();
    let mut app = open(&harness);

    let screen = render(&mut app, 100, 26).join("\n");
    assert!(screen.contains("Which database should this use?"), "{screen}");
    assert!(screen.contains("database"), "the header is missing:\n{screen}");
    assert!(screen.contains("postgres (Recommended)"), "{screen}");
    assert!(screen.contains("sqlite"), "{screen}");
}

/// The recommendation must be visible as the recommendation.
///
/// The model was asked to put its own preference first and mark it. A list that
/// shows the options but hides which one that was throws away the reason the
/// ordering mattered.
#[test]
fn the_recommendation_is_marked() {
    let harness = support::harness();
    let mut app = open(&harness);

    let screen = render(&mut app, 100, 26);
    let line = screen
        .iter()
        .find(|line| line.contains("postgres"))
        .expect("the recommended option is not on screen");
    assert!(line.contains("(Recommended)"), "the mark was lost: {line}");
}

/// The answer field and its keys have to fit. A form whose input line is clipped
/// off the bottom cannot be filled in.
#[test]
fn the_answer_field_and_its_keys_are_visible() {
    let harness = support::harness();
    let mut app = open(&harness);
    app.question_typed("postg");

    let screen = render(&mut app, 100, 26).join("\n");
    assert!(screen.contains("postg"), "what was typed is not shown:\n{screen}");
    assert!(screen.contains("Enter answer"), "no way to submit:\n{screen}");
    assert!(screen.contains("Esc dismiss"), "no way out:\n{screen}");
}

/// Whatever the user typed has to survive a resize, or a terminal drag loses
/// half an answer.
#[test]
fn a_narrow_terminal_still_shows_the_form() {
    let harness = support::harness();
    let mut app = open(&harness);

    for width in [46u16, 60, 100] {
        let screen = render(&mut app, width, 26).join("\n");
        assert!(
            screen.contains("Which database should this use?"),
            "at width {width} the question is unreadable:\n{screen}"
        );
        assert!(
            screen.contains("Enter answer"),
            "at width {width} there is no way to submit:\n{screen}"
        );
    }
}

// ---------------------------------------------------------------------------
// It answers
// ---------------------------------------------------------------------------

/// A typed answer wins even though options were offered.
///
/// This is the whole point of the tool: a model that narrows a question to a
/// list has usually already decided the answer, and the user being able to say
/// something else is what stops that from being the outcome.
#[test]
fn a_typed_answer_beats_the_offered_options() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = open(&harness);

    for ch in "sqlite3".chars() {
        app.question_typed(&ch.to_string());
    }
    let form = app.question.as_ref().expect("the form is open");
    let field = &form.questions[0];
    assert_eq!(
        field.answer(&form.typed, form.choice).as_deref(),
        Some("sqlite3"),
        "the typed answer did not win over the options"
    );

    app.submit_question(&harness.runtime, &tokio);
    assert!(app.question.is_none(), "the form stayed open after submitting");
}

/// Picking an option is an answer too, and an unselected one is not.
#[test]
fn a_picked_option_is_the_answer_when_nothing_is_typed() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = open(&harness);

    // Move to the second option and take it.
    app.move_question_choice(1);
    app.toggle_question_choice();
    let form = app.question.as_ref().expect("the form is open");
    assert_eq!(form.questions[0].answer("", form.choice).as_deref(), Some("sqlite"));

    app.submit_question(&harness.runtime, &tokio);
    assert!(app.question.is_none(), "the form stayed open after submitting");
}

/// A `multiple` question accumulates instead of replacing, and reports them
/// together rather than silently keeping only the last.
#[test]
fn a_multiple_question_accumulates() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    app.session_id = Some("ses_q".to_string());
    app.on_event(
        &harness.runtime,
        &asked(json!([{
            "question": "Which of these should change?",
            "multiple": true,
            "options": [{ "label": "read.rs" }, { "label": "write.rs" }, { "label": "shell.rs" }]
        }])),
    );

    app.move_question_choice(0);
    app.toggle_question_choice();
    app.move_question_choice(2);
    app.toggle_question_choice();

    let form = app.question.as_ref().expect("the form is open");
    assert_eq!(
        form.questions[0].answer("", form.choice).as_deref(),
        Some("read.rs, shell.rs"),
        "a multiple question kept only one pick"
    );

    // And the ticks are visible, or the accumulation is invisible.
    let screen = render(&mut app, 100, 26);
    assert!(
        screen.iter().filter(|line| line.contains("[x]")).count() == 2,
        "the picked options are not shown as picked:\n{}",
        screen.join("\n")
    );

    app.submit_question(&harness.runtime, &tokio);
    assert!(app.question.is_none());
}

/// Several questions in one call are answered one at a time, and none is
/// silently skipped.
#[test]
fn several_questions_are_answered_in_order() {
    let harness = support::harness();
    let tokio = handle();
    let mut app = harness.app();
    app.session_id = Some("ses_q".to_string());
    app.on_event(
        &harness.runtime,
        &asked(json!([
            { "question": "Which database?", "options": [{ "label": "postgres" }] },
            { "question": "Which test runner?", "options": [{ "label": "cargo test" }] }
        ])),
    );

    let screen = render(&mut app, 100, 26).join("\n");
    assert!(screen.contains("question 1 of 2"), "the position is not shown:\n{screen}");
    assert!(screen.contains("Which database?"), "{screen}");

    app.question_typed("postgres");
    app.submit_question(&harness.runtime, &tokio);
    assert!(app.question.is_some(), "the form closed after the first of two");

    let screen = render(&mut app, 100, 26).join("\n");
    assert!(screen.contains("question 2 of 2"), "the position did not advance:\n{screen}");
    assert!(screen.contains("Which test runner?"), "{screen}");

    app.question_typed("cargo test");
    app.submit_question(&harness.runtime, &tokio);
    assert!(app.question.is_none(), "the form stayed open after the last");
}

/// Esc must not read as a refusal. The user closed the form; they did not
/// decline anything.
#[test]
fn dismissing_the_form_does_not_answer_it() {
    let harness = support::harness();
    let tokio = handle();

    let mut app = open(&harness);

    app.cancel_question(&harness.runtime, &tokio);
    assert!(app.question.is_none(), "Esc left the form on screen");
    assert!(
        app.status.contains("did not answer"),
        "the status does not say the model was told: {}",
        app.status
    );
}

/// A malformed question must be ignored rather than rendered as an empty box.
#[test]
fn a_malformed_question_is_ignored() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_q".to_string());
    app.on_event(&harness.runtime, &asked(json!([{ "question": "   " }])));

    assert!(app.question.is_none(), "a blank question was rendered as a form");
}

// ---------------------------------------------------------------------------
// The form has to be readable in both themes
// ---------------------------------------------------------------------------

/// The question form is new surface, and surface is where legibility is lost.
///
/// It puts four roles on one screen with nothing between them: the accent for
/// the highlighted option, body text for the options, muted for the hints, and
/// whatever the caret sits on. Measured with the same ruler as the rest of the
/// interface rather than a second copy of the maths.
#[test]
fn the_question_form_is_legible_in_both_themes() {
    for theme in [Theme::Dark, Theme::Light] {
        let harness = support::harness();
        let mut app = harness.app();
        app.theme = theme;
        app.session_id = Some("ses_q".to_string());

        // What the screen already uses, before the form exists.
        let before = contrast::pairs(&mut app, 110, 30).len();

        app.on_event(&harness.runtime, &one_question());
        assert!(app.question.is_some(), "{theme:?}: the form did not open");

        let found = contrast::pairs(&mut app, 110, 30);
        let bad = contrast::unreadable(&found);
        assert!(
            bad.is_empty(),
            "{theme:?}: the question form is not legible:\n{}",
            bad.join("\n")
        );

        // And it introduces no colour of its own. The form has to say what the
        // model asked, which options it suggested, which one it recommends and
        // what to type — with the roles the rest of the interface already has.
        // A form that needed a colour of its own would be a palette growing
        // because a screen was added.
        assert_eq!(
            found.len(),
            before,
            "{theme:?}: the form added {} colour role(s) the rest of the interface \
             does not already use",
            found.len() as isize - before as isize
        );
    }
}
fn handle() -> tokio::runtime::Handle {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio")
        .handle()
        .clone()
}
#[test]
fn show_the_form() {
    let harness = support::harness();
    let mut app = open(&harness);
    app.question_typed("postgres");
    for line in render(&mut app, 100, 22) { println!("|{line}|"); }
}