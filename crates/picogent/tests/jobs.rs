//! Watching a background command.
//!
//! Two separate claims, tested separately. The unit tests in `jobs.rs` cover
//! the parsing — the part where build output is not text. These cover the part
//! where a correct view nobody can see is still a feature that does not exist:
//! that a job becomes *known*, that its output reaches the screen, and that the
//! screen says which job it is and whether it is done.

mod support {
    include!("support/mod.rs");
}

use neurust::shell::{Job, Outcome};
use picogent_tui::tui::state::{App, Mode};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::Value;

fn render(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| picogent_tui::tui::ui::draw(frame, app)).expect("draw");
    let buffer = terminal.backend().buffer().clone();
    let area = *buffer.area();
    (0..area.height)
        .map(|y| (0..area.width).map(|x| buffer.get(x, y).symbol()).collect::<String>())
        .collect()
}

fn local_chunk(
    harness: &support::Harness,
    job: &Job,
    cursor: u64,
) -> Result<picogent_client::protocol::ShellChunk, String> {
    harness
        .tokio
        .handle()
        .block_on(harness.engine.manager.shell.output(&job.id, cursor, 256 * 1024))
        .map(|chunk| picogent_client::protocol::ShellChunk {
            text: chunk.text,
            cursor: chunk.cursor,
            remaining: chunk.remaining,
            outcome: match chunk.outcome {
                Outcome::Running => picogent_client::protocol::ShellOutcome::Running,
                Outcome::Exited(code) => picogent_client::protocol::ShellOutcome::Exited(code),
                Outcome::Killed => picogent_client::protocol::ShellOutcome::Killed,
                Outcome::Interrupted => picogent_client::protocol::ShellOutcome::Interrupted,
            },
        })
}

fn open_local_view(app: &mut App, job: &Job, harness: &support::Harness, read: bool) {
    let mut view = picogent_tui::tui::jobs::OutputView::open(job);
    if read {
        view.refresh(local_chunk(harness, job, 0));
    }
    app.enter(Mode::Output(Box::new(view)));
}

fn refresh_local_view(app: &mut App, harness: &support::Harness) {
    let Some((session, id, cursor)) = app
        .output()
        .map(|view| (app.session_id.clone().unwrap_or_default(), view.id.clone(), view.cursor()))
    else {
        return;
    };
    let Some(job) = harness
        .tokio
        .handle()
        .block_on(harness.engine.manager.shell.list(Some(&session)))
        .into_iter()
        .find(|job| job.id == id)
    else {
        return;
    };
    let chunk = local_chunk(harness, &job, cursor);
    if let Some(view) = app.output_mut() {
        view.refresh(chunk);
    }
}

fn event(kind: &str, data: Value) -> neurust::bus::Event {
    neurust::bus::Event {
        id: "evt_1".into(),
        created: 0,
        kind: kind.to_string(),
        session_id: Some("ses_test".to_string()),
        data,
        seq: None,
        durable: false,
    }
}

/// A job as the shell publishes it, so the payload under test is the real one
/// rather than a shape that happens to deserialize.
fn job_payload(id: &str, command: &str, outcome: Outcome) -> Value {
    serde_json::to_value(Job {
        id: id.into(),
        session_id: "ses_test".into(),
        command: command.into(),
        workdir: std::path::PathBuf::from("/w"),
        path: std::path::PathBuf::from(format!("/tmp/{id}.out")),
        started_at: 1000,
        sequence: 1,
        elapsed_ms: Some(4000),
        outcome,
        bytes: 64,
    })
    .expect("a job must serialise")
}

/// An app on a session, with a job the shell has announced.
fn with_running_job(harness: &support::Harness) -> App {
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.on_event(
        &harness.runtime,
        &event("shell.started", job_payload("sh_abc", "cargo build --release", Outcome::Running)),
    );
    app
}

// Knowing there is something to watch

/// The whole point. A ten-minute build that says nothing on screen is
/// indistinguishable from a hang, and the user has no way to find out otherwise.
#[test]
fn a_running_background_command_is_advertised() {
    let harness = support::harness();
    let mut app = with_running_job(&harness);

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(screen.contains("1 running"), "a running build is not on screen:\n{screen}");
}

/// Advertising a command the user cannot open would be worse than silence.
#[test]
fn the_advertisement_says_how_to_get_there() {
    let harness = support::harness();
    let mut app = with_running_job(&harness);

    assert!(
        render(&mut app, 100, 24).join("\n").contains("/jobs"),
        "the user is told a build is running but not how to watch it"
    );
}

/// Several builds at once is the ordinary case, and the count has to be the real
/// one. "1 running" while three are going sends the user looking for a second.
#[test]
fn every_running_command_is_counted() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    for id in ["sh_a", "sh_b", "sh_c"] {
        app.on_event(
            &harness.runtime,
            &event("shell.started", job_payload(id, "cargo build", Outcome::Running)),
        );
    }

    assert!(render(&mut app, 100, 24).join("\n").contains("3 running"));
}

/// A finished command stays available in the job history but is no longer
/// counted as running in either the status hint or the activity panel.
#[test]
fn a_finished_command_stops_being_advertised() {
    let harness = support::harness();
    let mut app = with_running_job(&harness);
    assert!(render(&mut app, 100, 24).join("\n").contains("1 running"));

    app.on_event(
        &harness.runtime,
        &event(
            "shell.finished",
            job_payload("sh_abc", "cargo build --release", Outcome::Exited(0)),
        ),
    );

    let screen = render(&mut app, 100, 24).join("\n");
    assert_eq!(app.jobs_hint().as_deref(), Some("/jobs"));
    assert!(screen.contains("0 running · 1 total"), "the history count is wrong:\n{screen}");
}

/// Another session's build is not this screen's business. Listing it would invite
/// the user to stop work they know nothing about.
#[test]
fn another_sessions_build_is_not_advertised() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());

    let mut theirs =
        event("shell.started", job_payload("sh_theirs", "cargo build", Outcome::Running));
    theirs.session_id = Some("ses_other".into());
    app.on_event(&harness.runtime, &theirs);

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(
        !screen.contains("1 running"),
        "another session's build is on this status bar:\n{screen}"
    );
}

// Watching it

/// The command has to be on screen with its state. A viewer showing one line of
/// text and no idea which build it belongs to is not usable with more than one
/// running.
#[test]
fn the_command_list_says_which_command_and_how_it_is_doing() {
    let harness = support::harness();
    let mut app = with_running_job(&harness);
    app.enter(Mode::Jobs);
    app.jobs_index = 0;

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(screen.contains("cargo build --release"), "{screen}");
    assert!(screen.contains("sh_abc"), "the id is not shown, so two builds look alike:\n{screen}");
    assert!(screen.contains("running"), "the state is not shown:\n{screen}");
}

/// A failure is a failure on screen too. A list that renders `exit 1` in the
/// same colour as success is the display version of hiding the exit code.
#[test]
fn a_failed_command_does_not_look_like_a_successful_one() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.on_event(
        &harness.runtime,
        &event("shell.finished", job_payload("sh_bad", "cargo test", Outcome::Exited(101))),
    );
    app.enter(Mode::Jobs);
    app.jobs_index = 0;

    assert!(render(&mut app, 100, 24).join("\n").contains("failed"));
}

/// Nothing to watch has to say so. A blank panel is indistinguishable from a
/// rendering failure.
#[test]
fn an_empty_command_list_says_there_is_nothing() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.enter(Mode::Jobs);

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(
        screen.contains("Nothing running"),
        "an empty list is indistinguishable from a broken one:\n{screen}"
    );
}

// The output view

/// A view over real spool output, so the test exercises the reader rather than
/// a hand-built string that always parses.
fn viewing(harness: &support::Harness, command: &str) -> (App, String) {
    let handle = harness.tokio.handle();
    let job = handle
        .block_on(harness.engine.manager.shell.start(neurust::shell::Start {
            session_id: "ses_test".into(),
            command: command.into(),
            workdir: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            shell_program: if cfg!(windows) { "powershell".into() } else { "/bin/sh".into() },
            shell_args: if cfg!(windows) {
                vec!["-NoLogo".into(), "-NoProfile".into(), "-Command".into(), command.into()]
            } else {
                vec!["-c".into(), command.into()]
            },
            wait: None,
        }))
        .expect("the command should start");

    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.jobs = handle.block_on(harness.engine.manager.shell.list(Some("ses_test")));
    app.jobs_index = 0;
    open_local_view(&mut app, &job, harness, true);

    // Wait for the *first* thing it wrote, not for all of it. Draining the whole
    // file here would let a test about output arriving after the view opened
    // pass before anything arrived, which is the opposite of what it claims.
    for _ in 0..200 {
        if app.output().is_some_and(|view| !view.lines().is_empty() || view.outcome.is_some()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
        refresh_local_view(&mut app, harness);
    }
    (app, job.id)
}

/// Waits for the command on screen to finish, rather than sleeping a guess.
fn settle(app: &mut App, harness: &support::Harness) {
    for _ in 0..200 {
        refresh_local_view(app, harness);
        if app.output().is_some_and(|view| view.outcome.is_some()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let seen = app
        .output()
        .map(|view| {
            format!(
                "outcome={:?} lines={} behind={}",
                view.outcome,
                view.lines().len(),
                view.behind
            )
        })
        .unwrap_or_else(|| "no view".to_string());
    panic!("the command never finished: {seen}");
}

/// The rendered screen with its title and footer rows removed.
///
/// The header shows the command being watched, so asserting against the whole
/// screen finds the marker *in the title* — a test that passes without ever
/// rendering a line of what the command printed. `echo marker-line` puts
/// `marker-line` in the title bar, and `exit 7` puts `exit 7` there.
fn body(app: &mut App, width: u16, height: u16) -> String {
    let rows = render(app, width, height);
    rows[1..rows.len() - 1].join("\n")
}

/// The feature. A command the user started has to be readable, and readable
/// while it is still running.
#[test]
fn a_running_commands_output_is_on_screen() {
    let harness = support::harness();
    let (mut app, id) = viewing(&harness, "echo marker-line");

    assert!(
        body(&mut app, 100, 24).contains("marker-line"),
        "the output itself never reached the screen"
    );
    let screen = render(&mut app, 100, 24).join("\n");
    assert!(
        screen.contains(&id[..12.min(id.len())]),
        "which command this is, is not shown:\n{screen}"
    );
}

/// The view has to say the command is still running. A log that stops growing
/// looks identical to a command that stopped.
///
/// Driven from a constructed `Outcome::Running` rather than from a real process
/// that sleeps. The claim is about how the view renders a running job, and the
/// view is a pure function of the job list — so a real process bought a race and
/// no coverage. It was a three-second window asserted with no margin, and under a
/// whole-workspace run that window elapsed between the spawn and the render, so
/// the view correctly said "exited" and the test failed. The process version was
/// measuring the scheduler.
#[test]
fn the_view_says_a_command_is_still_running() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.on_event(
        &harness.runtime,
        &event("shell.started", job_payload("sh_slow", "cargo build --release", Outcome::Running)),
    );
    app.jobs = vec![Job {
        id: "sh_slow".into(),
        session_id: "ses_test".into(),
        command: "cargo build --release".into(),
        workdir: std::path::PathBuf::from("/w"),
        path: std::path::PathBuf::from("/tmp/sh_slow.out"),
        started_at: 1000,
        sequence: 1,
        elapsed_ms: None,
        outcome: Outcome::Running,
        bytes: 0,
    }];
    app.jobs_index = 0;
    let job = app.jobs[0].clone();
    open_local_view(&mut app, &job, &harness, false);

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(screen.contains("running"), "a running command is not labelled as such:\n{screen}");
}

/// And the same view, one state on: the label has to change, or "running" says
/// nothing. Without both halves the assertion above would pass on a view that
/// printed the word unconditionally.
#[test]
fn the_same_view_stops_saying_running_once_the_command_exits() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.jobs = vec![Job {
        id: "sh_done".into(),
        session_id: "ses_test".into(),
        command: "cargo build --release".into(),
        workdir: std::path::PathBuf::from("/w"),
        path: std::path::PathBuf::from("/tmp/sh_done.out"),
        started_at: 1000,
        sequence: 1,
        elapsed_ms: Some(4000),
        outcome: Outcome::Exited(0),
        bytes: 64,
    }];
    app.jobs_index = 0;
    let job = app.jobs[0].clone();
    open_local_view(&mut app, &job, &harness, false);

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(
        !screen.contains("still running"),
        "a finished command is still labelled as running:\n{screen}"
    );
}

/// Output written after the view opened has to appear. A viewer that took one
/// snapshot is a `cat`, not a way to watch a build.
#[test]
fn output_written_after_opening_still_appears() {
    let harness = support::harness();
    let late = if cfg!(windows) {
        "echo early; Start-Sleep -Milliseconds 700; echo late-arrival"
    } else {
        "echo early; sleep 0.7; echo late-arrival"
    };
    let (mut app, _) = viewing(&harness, late);

    // The first line is there and the second is not yet. Without this the test
    // would pass on a view that had simply read the whole file once.
    let opened = body(&mut app, 100, 24);
    assert!(opened.contains("early"), "the first line never arrived:\n{opened}");
    assert!(
        !opened.contains("late-arrival"),
        "the whole output was already read before the test started polling, so \
         this test is not about arrival:\n{opened}"
    );

    let mut appeared = false;
    for _ in 0..200 {
        refresh_local_view(&mut app, &harness);
        if body(&mut app, 100, 24).contains("late-arrival") {
            appeared = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(appeared, "output written after the view opened never appeared");
}

/// A failure's exit code has to be visible. The model is told; the user, who is
/// watching a red build, is not otherwise.
#[test]
fn a_failing_command_shows_its_exit_code() {
    let harness = support::harness();
    let (mut app, _) = viewing(&harness, "exit 7");
    settle(&mut app, &harness);

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(screen.contains("exit 7"), "the exit code is not on screen:\n{screen}");
}

/// The key hints are how a user finds out what they can do. A viewer that
/// swallows keys with nothing on screen to explain it is worse than no viewer.
#[test]
fn the_view_says_how_to_get_out_and_how_to_scroll() {
    let harness = support::harness();
    let (mut app, _) = viewing(&harness, "echo x");
    let screen = render(&mut app, 100, 24).join("\n");

    assert!(screen.contains("Esc back"), "no way out is advertised:\n{screen}");
    assert!(screen.contains("follow"), "following is not advertised:\n{screen}");
}

/// A log missing its start must say so. Silence about truncation is how a
/// truncated log comes to be read as complete.
#[test]
fn a_truncated_log_says_lines_were_dropped() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    let mut view = picogent_tui::tui::jobs::OutputView::open(
        &serde_json::from_value(job_payload("sh_big", "cargo build", Outcome::Running))
            .expect("job"),
    );
    let flood: String =
        (0..picogent_tui::tui::jobs::MAX_ROWS + 3).map(|n| format!("line {n}\n")).collect();
    view.ingest(&flood, flood.len() as u64);
    app.enter(Mode::Output(Box::new(view)));

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(screen.contains("dropped"), "the log is silently missing its first lines:\n{screen}");
}

/// The viewer takes the whole screen. A half-covered transcript behind a log
/// invites the reader to think the log ends where the panel does.
#[test]
fn the_view_covers_the_transcript() {
    let harness = support::harness();
    let (mut app, _) = viewing(&harness, "echo only-this");
    app.rows.push(picogent_tui::tui::state::Row::User {
        id: "msg_1".into(),
        text: "a message the viewer should hide".into(),
    });

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(!screen.contains("a message the viewer should hide"), "the transcript shows through");
}

/// A build is exactly when the model decides it needs to ask something. If the
/// viewer is drawn over the question, the turn is blocked on an answer nobody
/// can see — a hang with no cause on screen.
#[test]
fn a_question_asked_while_watching_is_still_visible() {
    let harness = support::harness();
    let (mut app, _) = viewing(&harness, "echo building");
    app.on_event(
        &harness.runtime,
        &event(
            "question.asked",
            serde_json::json!({
                "id": "qst_1",
                "questions": [{
                    "question": "which database should this use",
                    "header": "database",
                    "options": [
                        { "label": "postgres", "description": "already a dependency" },
                        { "label": "sqlite", "description": "nothing to run" },
                    ],
                }],
            }),
        ),
    );
    assert!(app.question.is_some(), "the question did not reach the view");

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(
        screen.contains("which database should this use"),
        "the question is behind the output view; the turn is waiting on an \
         answer the user cannot see:\n{screen}"
    );
}

/// The same for a permission. It blocks the turn just as hard, and it is the one
/// the user must answer to unstick it.
#[test]
fn a_permission_asked_while_watching_is_still_visible() {
    let harness = support::harness();
    let (mut app, _) = viewing(&harness, "echo building");
    app.ask = Some(picogent_tui::tui::state::Ask {
        id: "prm_1".into(),
        action: "run this command".into(),
        resources: vec!["rm -rf build".into()],
        message: None,
        source: None,
        metadata: None,
        policy: None,
    });

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(
        screen.contains("run this command"),
        "the permission prompt is behind the output view:\n{screen}"
    );
}
