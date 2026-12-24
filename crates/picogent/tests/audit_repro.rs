//! Regression guards for security findings from the October 2026 review.

use neurust::shell::{Job, Outcome};

fn job() -> Job {
    Job {
        id: "sh_1".into(),
        session_id: "ses_1".into(),
        command: "printf x".into(),
        workdir: std::path::PathBuf::from("."),
        path: std::path::PathBuf::from("x"),
        started_at: 0,
        sequence: 0,
        elapsed_ms: None,
        outcome: Outcome::Running,
        bytes: 0,
    }
}

/// Ingests and finalizes, so the assertion is about `strip_escapes` rather than
/// about line buffering — `ingest` holds the last partial line until a break
/// or a `flush`.
fn rendered(text: &str) -> Vec<String> {
    let mut view = picogent_tui::tui::jobs::OutputView::open(&job());
    view.ingest(text, 0);
    view.flush();
    view.lines().to_vec()
}

/// FINDING (high, FIXED — 2.17): `strip_escapes` advanced two bytes past a bare
/// ESC without checking whether the second byte starts a multi-byte character.
/// `ESC` + U+00E9 is `1b c3 a9`; the naive `at += 2` landed on `a9`, a
/// continuation byte, and the next slice panicked.
///
/// Reachable from any background job: `Shell::read_bytes` copies the child's raw
/// stdout/stderr to the spool verbatim and returns it losslessly, so any command
/// emitting a bare ESC before non-ASCII text crashed the TUI. The panic unwound
/// through `loop_.rs` before `disable_raw_mode()`, leaving the terminal in raw
/// mode.
///
/// Fix: ESC + an ASCII byte is a complete two-character escape sequence and is
/// dropped; a byte >= 0x80 starts a multi-byte character, so only the ESC is
/// consumed and the character survives.
#[test]
fn a_bare_escape_before_a_multibyte_character_does_not_panic() {
    let result = std::panic::catch_unwind(|| rendered("\u{1b}\u{e9}"));
    assert!(result.is_ok(), "stripping a bare ESC must not panic");
}

/// The other half of the same defect: even where it did not panic, the character
/// following a bare ESC was dropped from the output.
#[test]
fn escape_stripping_preserves_the_following_character() {
    assert_eq!(rendered("\u{1b}\u{e9}"), vec!["\u{e9}".to_string()]);
}

/// Every width of UTF-8 lead byte, not just one — the old code stepped over
/// whatever followed the ESC.
#[test]
fn a_bare_escape_before_any_multibyte_character_does_not_panic() {
    for text in ["\u{1b}\u{e9}", "\u{1b}\u{20ac}", "\u{1b}\u{1f600}", "\u{1b}\u{41}\u{1b}\u{e9}"] {
        assert!(std::panic::catch_unwind(|| rendered(text)).is_ok(), "`{text:?}` must not panic");
    }
}

/// A bare ESC before a real two-character escape sequence must still swallow the
/// whole sequence — the fix must not make `ESC c` (reset) leak through as `c`.
#[test]
fn a_bare_escape_before_an_ascii_sequence_still_drops_it() {
    assert_eq!(rendered("a\u{1b}cb"), vec!["ab".to_string()]);
}

/// The sequences that already worked must keep working.
#[test]
fn known_sequences_are_still_stripped() {
    assert_eq!(
        rendered("\u{1b}[31mred\u{1b}[0m \u{1b}]0;title\u{7}plain"),
        vec!["red plain".to_string()]
    );
}

/// Text with no escapes at all is untouched.
#[test]
fn plain_text_is_unchanged() {
    assert_eq!(rendered("héllo wörld"), vec!["héllo wörld".to_string()]);
}
