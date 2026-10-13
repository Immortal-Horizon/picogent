//! What the user actually sees.
//!
//! The state tests assert the view *has* a number; this asserts the number
//! reaches the screen. Those are different claims, and the gap between them is
//! where a rendered-but-never-displayed row goes to hide — the Phase-3 failure
//! again, one layer up.

mod support {
    include!("support/mod.rs");
}

use picogent_tui::state::{App, Row};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::json;

/// Draws the app into an off-screen terminal and returns the lines it wrote.
fn render(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| picogent_tui::ui::draw(frame, app)).expect("draw");
    let buffer = terminal.backend().buffer().clone();
    let area = *buffer.area();
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buffer.get(x, y).symbol())
                .collect::<String>()
        })
        .collect()
}

fn event(kind: &str, data: serde_json::Value) -> picogent_core::bus::Event {
    picogent_core::bus::Event {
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
        Row::Reasoning { text: "thinking".into() },
        Row::Tool {
            id: "call_1".into(),
            name: "read".into(),
            status: "completed".into(),
            detail: "some output".into(),
            failed: false,
        },
        Row::Step { text: "10 tokens in 0.1s".into(), tokens: 10, cost: 0.0, duration_ms: 100 },
        Row::Notice { text: "something happened".into() },
    ];

    let screen = render(&mut app, 100, 24).join("\n");
    for expected in ["a question", "an answer", "thinking", "read", "10 tokens", "something happened"] {
        assert!(screen.contains(expected), "`{expected}` did not render:\n{screen}");
    }
}
