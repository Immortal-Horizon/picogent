//! What the user actually sees.
//!
//! The state tests assert the view *has* a number; this asserts the number
//! reaches the screen. Those are different claims, and the gap between them is
//! where a rendered-but-never-displayed row goes to hide — the Phase-3 failure
//! again, one layer up.

mod support {
    include!("support/mod.rs");
}

use picogent_tui::tui::state::{App, Row};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

/// Draws the app into an off-screen terminal and returns the lines it wrote.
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

fn event(kind: &str, data: serde_json::Value) -> neurust::bus::Event {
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

/// A step's cost has to be *readable*, not merely present. If the number only
/// existed in the state, this test would pass while the user saw nothing.
#[test]
fn a_step_cost_is_visible_on_screen() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.viewport = 20;
    app.on_event(
        &harness.runtime,
        &event(
            "session.step.ended",
            json!({
                "assistantMessageID": "msg_1",
                "tokens": {"input": 1200, "output": 300, "reasoning": 50, "cacheRead": 900},
                "cost": 0.0175,
                "durationMs": 4200,
            }),
        ),
    );

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(screen.contains("1550 tokens"), "the step cost is not on screen:\n{screen}");
    assert!(screen.contains("4.2s"), "the step timing is not on screen:\n{screen}");
    assert!(screen.contains("$0.0175"), "the step price is not on screen:\n{screen}");
}

/// The status bar carries the running total, so the user can see the cost of a
/// long session without summing anything.
#[test]
fn the_running_total_is_in_the_status_bar() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.viewport = 20;
    for _ in 0..2 {
        app.on_event(
            &harness.runtime,
            &event(
                "session.step.ended",
                json!({
                    "assistantMessageID": "msg_1",
                    "tokens": {"input": 1000, "output": 0, "reasoning": 0, "cacheRead": 0},
                    "cost": 0.25,
                    "durationMs": 1000,
                }),
            ),
        );
    }
    app.status = "done".to_string();

    let screen = render(&mut app, 120, 24).join("\n");
    assert!(screen.contains("2 steps"), "the step count is not in the status bar:\n{screen}");
    assert!(screen.contains("2000 tokens"), "the token total is not in the status bar:\n{screen}");
    assert!(screen.contains("$0.5000"), "the running cost is not in the status bar:\n{screen}");
}

/// A narrow terminal must drop the totals rather than push the key hints off the
/// edge. The key hints are how you get out.
#[test]
fn a_narrow_terminal_keeps_the_key_hints() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.viewport = 20;
    app.on_event(
        &harness.runtime,
        &event(
            "session.step.ended",
            json!({
                "assistantMessageID": "msg_1",
                "tokens": {"input": 1000, "output": 0},
                "cost": 0.25,
                "durationMs": 1000,
            }),
        ),
    );

    let screen = render(&mut app, 46, 24).join("\n");
    assert!(
        screen.contains("Ctrl+C"),
        "the key hints were pushed off a narrow terminal:\n{screen}"
    );
}

/// The renderer must survive every row type. A row the renderer does not know
/// about is a panic in the draw loop, which takes the app down mid-turn.
#[test]
fn every_row_type_renders() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.viewport = 20;
    app.rows = vec![
        Row::User { id: "msg_u1".into(), text: "a question".into() },
        Row::Assistant { id: "msg_a1".into(), text: "an answer".into() },
        Row::Reasoning { id: "msg_reasoning".into(), text: "thinking".into(), expanded: false },
        Row::Tool {
            id: "call_1".into(),
            name: "read".into(),
            status: "completed".into(),
            detail: "some output".into(),
            failed: false,
            diff: None,
            diff_path: None,
            diff_before: None,
            diff_after: None,
            review_changes: Vec::new(),
        },
        Row::Step { text: "10 tokens in 0.1s".into(), tokens: 10, cost: 0.0, duration_ms: 100 },
        Row::Notice { text: "something happened".into() },
    ];

    let screen = render(&mut app, 100, 24).join("\n");
    for expected in
        ["a question", "an answer", "thinking", "read", "10 tokens", "something happened"]
    {
        assert!(screen.contains(expected), "`{expected}` did not render:\n{screen}");
    }
}

// Session tabs

/// Builds a view over titled sessions, with the one at `open` current.
///
/// The list is built by hand rather than through `runtime.sessions()`, which
/// filters by a project id derived from the working directory — so anything
/// seeded here under a made-up project id would come back empty, and the fixture
/// would quietly test an app with no sessions at all.
fn with_sessions(app: &mut App, titles: &[String], open: usize) {
    app.sessions = titles
        .iter()
        .enumerate()
        .map(|(index, title)| picogent_client::protocol::SessionSummary {
            id: format!("ses_{index}"),
            parent_id: None,
            forked_from: None,
            project_id: "prj_r".to_string(),
            title: Some(title.clone()),
            agent_id: None,
            model_ref: None,
            permission_mode: "prompt".to_owned(),
            policy_generation: 0,
            pinned: false,
            created_at: index as i64,
            updated_at: index as i64,
            archived_at: None,
            tokens: picogent_client::protocol::SessionTokenUsage::default(),
            cost: 0.0,
        })
        .collect();
    app.session_id = Some(format!("ses_{open}"));
    app.session_index =
        app.sessions.iter().position(|s| Some(&s.id) == app.session_id.as_ref()).unwrap_or(0);
    app.rows = vec![Row::Notice { text: "body".into() }];
}

/// One session is not a tab bar. The title alone already says which session you
/// are in, and a strip of one is the chrome with nothing to do.
#[test]
fn a_single_session_gets_no_tab_bar() {
    let harness = support::harness();
    let mut app = harness.app();
    with_sessions(&mut app, &["only one".to_string()], 0);

    let screen = render(&mut app, 100, 24).join("\n");
    assert!(screen.contains("only one"), "the session title is not on screen:\n{screen}");
    assert!(!screen.contains('▎') && !screen.contains('▌'), "a single session got a tab bar");
}

/// With several sessions you cannot see the others at all, and the switcher is
/// modal — you have to enter it, move, and guess. The strip answers "what else
/// is there" without leaving the transcript.
#[test]
fn several_sessions_are_all_visible_without_opening_the_switcher() {
    let harness = support::harness();
    let mut app = harness.app();
    with_sessions(&mut app, &["alpha work".into(), "beta work".into(), "gamma work".into()], 1);

    let screen = render(&mut app, 110, 24).join("\n");
    for title in ["alpha work", "beta work", "gamma work"] {
        assert!(screen.contains(title), "{title:?} is not on screen:\n{screen}");
    }
}

/// A session you left working has to be visible as working. This is the reason
/// the strip exists at all: the event filter drops every event for a session you
/// are not in, so without this there was no way to know one was still running.
#[test]
fn a_session_left_running_is_marked_as_running() {
    let harness = support::harness();
    let mut app = harness.app();
    with_sessions(&mut app, &["busy one".to_string(), "idle one".to_string()], 0);

    let before = render(&mut app, 110, 24).join("\n");
    app.on_event(
        &harness.runtime,
        &neurust::bus::Event {
            id: "evt".into(),
            created: 0,
            kind: neurust::bus::kind::SESSION_EXECUTION_STARTED.into(),
            session_id: Some("ses_1".into()),
            data: json!({}),
            seq: None,
            durable: false,
        },
    );
    let after = render(&mut app, 110, 24);

    assert_ne!(
        before,
        after.join("\n"),
        "starting a turn in another session changed nothing on screen"
    );
    // The marker sits next to the session that is running, not on the open one.
    let running_line = after
        .iter()
        .find(|line| line.contains("idle one"))
        .expect("the running session is not on screen at all");
    assert!(
        running_line.contains('●'),
        "the session with a turn in flight is not marked: {running_line}"
    );
}

/// The strip must never be the reason something important is pushed off. A
/// narrow terminal loses tabs, not the session you are in.
/// The strip must never be the reason something important is pushed off. A
/// narrow terminal loses tabs, not the session you are in.
///
/// 46 is the floor the hint line already sets by itself — the hints are 38
/// columns and no arrangement shows them in fewer. This asserts the strip adds
/// no cost on top of that floor, not that the floor moves.
#[test]
fn a_narrow_terminal_keeps_the_session_you_are_in() {
    let harness = support::harness();
    let mut app = harness.app();
    with_sessions(
        &mut app,
        &["a very long session title indeed".into(), "another long one".into(), "third".into()],
        2,
    );

    for width in [46u16, 50, 60, 110] {
        let screen = render(&mut app, width, 24).join("\n");
        assert!(
            screen.contains("third"),
            "at width {width} the open session is not on screen:\n{screen}"
        );
        assert!(
            screen.contains("Ctrl+C quit"),
            "at width {width} the way out was pushed off:\n{screen}"
        );
    }
}

/// At that floor the *other* sessions are what gives way — counted, not dropped
/// in silence. A strip that quietly shows two of nine is lying about how many.
#[test]
fn a_narrow_terminal_admits_what_it_dropped() {
    let harness = support::harness();
    let mut app = harness.app();
    with_sessions(
        &mut app,
        &["a very long session title indeed".into(), "another long one".into(), "third".into()],
        2,
    );

    let screen = render(&mut app, 46, 24).join("\n");
    assert!(screen.contains("more"), "tabs were dropped without saying how many:\n{screen}");
    assert!(screen.contains("third"), "and the session you are in was among them:\n{screen}");
}

/// Short titles are the harder case, not the easy one.
///
/// With long titles so few fit that the "+N more" notice has room left over.
/// With short titles they all nearly fit — and the layout used to add the
/// notice only if it happened to still fit, so a terminal wide enough for the
/// tabs but not the notice dropped them in silence. Caught by rendering the
/// strip and reading it.
#[test]
fn short_titles_are_still_counted_when_they_do_not_fit() {
    let harness = support::harness();
    let mut app = harness.app();
    with_sessions(&mut app, &["a".into(), "b".into(), "c".into(), "d".into(), "e".into()], 0);

    for width in [20u16, 30, 40, 46, 60] {
        let screen = render(&mut app, width, 24).join("\n");
        let shown =
            ["a", "b", "c", "d", "e"].iter().filter(|t| screen.contains(&format!(" {t} "))).count();
        // The invariant is conditional, and deliberately so: the notice is owed
        // only when something was actually left out. Asserting it
        // unconditionally would be asserting a lie at the widths where
        // everything fits.
        assert_eq!(
            screen.contains("more"),
            shown < 5,
            "at width {width}, {shown} of 5 sessions are shown but the `+N more` \
             notice says the opposite:\n{screen}"
        );
        assert!(screen.contains(" a "), "at width {width} the open session was dropped:\n{screen}");
    }
}

/// Hidden tabs are counted rather than silently dropped. A strip that quietly
/// shows four of nine sessions is lying about how many there are.
#[test]
fn hidden_tabs_are_counted() {
    let harness = support::harness();
    let mut app = harness.app();
    let titles: Vec<String> = (0..9).map(|i| format!("session number {i}")).collect();
    let borrowed: Vec<&str> = titles.iter().map(String::as_str).collect();
    with_sessions(&mut app, &titles, 0);

    let wide = render(&mut app, 200, 24).join("\n");
    assert!(
        borrowed.iter().all(|t| wide.contains(t)),
        "a wide terminal should show every session:\n{wide}"
    );
    assert!(!wide.contains("more"), "nothing is hidden at width 200: {wide}");

    let narrow = render(&mut app, 40, 24).join("\n");
    assert!(narrow.contains("more"), "a narrow terminal hid sessions without saying so:\n{narrow}");
}

/// The strip replaces the old single-session header rather than being drawn
/// above it, so a wide terminal does not carry both.
#[test]
fn the_strip_replaces_the_old_header() {
    let harness = support::harness();
    let mut app = harness.app();
    with_sessions(&mut app, &["one".to_string(), "two".to_string()], 0);

    let screen = render(&mut app, 110, 24);
    let header = &screen[0];
    assert!(
        header.contains("one") && header.contains("two"),
        "the header does not carry both sessions: {header}"
    );
    assert!(!header.contains("ses_"), "the header still shows a raw session id: {header}");
    // And the transcript below it is untouched.
    assert!(
        screen.iter().any(|line| line.contains("body")),
        "the transcript did not survive the header change:\n{}",
        screen.join("\n")
    );
}

// Notices that span several lines

/// The display column `word` starts at, counting characters.
///
/// Not `str::find`: the transcript's border is a three-byte box-drawing
/// character, so a byte index names a column the eye never sees. Two rows that
/// line up perfectly can have different byte offsets, and a test comparing byte
/// offsets then fails on correct output — which it did, once.
fn column_of(line: &str, word: &str) -> usize {
    line.char_indices()
        .find_map(|(index, _)| {
            line[index..].starts_with(word).then_some(line[..index].chars().count())
        })
        .unwrap_or_else(|| panic!("{word:?} is not on this row: {line:?}"))
}

/// A notice containing newlines renders as several rows.
///
/// `/stats` builds one `Notice` holding a total and a per-model breakdown
/// separated by `\n`. `Row::Notice` used to wrap the whole string in one `Span`,
/// and ratatui writes a `Span` to the grid as characters — so the newlines were
/// painted into cells as control characters and the breakdown was unreadable
/// rather than absent.
///
/// Asserted on the screen because the defect was a rendering one: the row sat in
/// `app.rows` either way, and only the buffer shows the difference. This is the
/// The regression appeared again - the row was present, so a state-level test passed
/// while the screen showed mojibake.
#[test]
fn a_notice_containing_newlines_becomes_several_rows() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.inspector_open = false;
    app.rows.push(Row::Notice {
        text: "last 30 days | 1200 in | 300 out | $0.0042\n  anthropic/claude | $0.0031\n  openai/gpt | $0.0011"
            .into(),
    });

    let screen = render(&mut app, 100, 24);
    let total = screen
        .iter()
        .position(|line| line.contains("last 30 days"))
        .unwrap_or_else(|| panic!("the notice did not reach the screen:\n{}", screen.join("\n")));

    assert!(
        screen[total + 1].contains("anthropic/claude"),
        "the per-model breakdown is not on the next row, so /stats shows one \
         line of control characters instead of a breakdown:\n{}",
        screen.join("\n")
    );
    assert!(
        screen[total + 2].contains("openai/gpt"),
        "the second breakdown row is missing too:\n{}",
        screen.join("\n")
    );
}

/// Only the first line carries the marker, and the text lines up across them.
///
/// A continuation line marked as its own notice would read as three unrelated
/// remarks; indented one column left of the marker it reads as one. So the
/// words line up, not the markers.
#[test]
fn a_notices_continuation_lines_read_as_part_of_the_first() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.inspector_open = false;
    app.rows.push(Row::Notice { text: "first line\nsecond line".into() });

    let screen = render(&mut app, 60, 24);
    let first = screen
        .iter()
        .find(|line| line.contains("first line"))
        .unwrap_or_else(|| panic!("first notice line missing:\n{}", screen.join("\n")));
    let second = screen
        .iter()
        .find(|line| line.contains("second line"))
        .unwrap_or_else(|| panic!("second notice line missing:\n{}", screen.join("\n")));

    assert!(first.contains('\u{b7}'), "the first line should carry the notice marker: {first:?}");
    assert!(
        !second.contains('\u{b7}'),
        "a continuation line is marked as its own notice: {second:?}"
    );
    assert_eq!(
        column_of(first, "first"),
        column_of(second, "second"),
        "the continuation should line up under the text, not under the marker:\n{first:?}\n{second:?}"
    );
}

/// A single-line notice is unchanged: one row, marker, no trailing blank.
#[test]
fn a_one_line_notice_is_still_one_row() {
    let harness = support::harness();
    let mut app = harness.app();
    app.session_id = Some("ses_test".to_string());
    app.inspector_open = false;
    app.rows.push(Row::Notice { text: "just this".into() });

    let screen = render(&mut app, 60, 24);
    let row = screen
        .iter()
        .position(|line| line.contains("just this"))
        .unwrap_or_else(|| panic!("notice missing:\n{}", screen.join("\n")));
    assert!(screen[row].contains('\u{b7}'));
    assert!(!screen[row + 1].contains("just this"), "one notice is spilling onto a second row");
}
