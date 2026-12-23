//! Background commands, seen from the user's side.
//!
//! Background shell is invisible without this. The model can read a job's
//! output through the tool, but the user was told "started as `sh_...`" and then
//! had nothing for the ten minutes the build took.
//!
//! ## Why the parsing is here and not in the spool
//!
//! Build output is not text. It is progress bars rewriting one line with `\r`,
//! colour escapes, and chunks that arrive mid-escape or mid-word. Read naively
//! it is unreadable *and* grows without bound — a spinner emits thousands of
//! frames that all look like output.
//!
//! ## What is deliberately not here
//!
//! **Escapes are removed, not honoured.** Parsing 16 colours out of a log and
//! painting them would let a build's own palette fight the theme's contrast
//! rules, and a viewer exists to be read. The model's copy of the output still
//! has them.
//!
//! **The viewer does not resume the turn or claim to.** It reports what has been
//! written. A job that is still running says so.

use std::time::Duration;

use neurust::shell::{Job, Outcome};

/// Lines retained before the oldest are dropped.
///
/// A runaway `yes` or a chatty test suite would otherwise grow this list until
/// the process is killed for memory, in a view the user opened to watch a
/// build. The cap is a number the header states, because a silently truncated
/// log is a log that lies about being complete.
pub const MAX_ROWS: usize = 2_000;

/// How often an open viewer refetches.
///
/// Faster than this and a screen of static text redraws for nothing; slower and
/// a build looks stalled between steps that are seconds apart.
pub const POLL: Duration = Duration::from_millis(250);

/// A job being watched.
///
/// `Clone` because `Mode::Output` carries one and a test wants to assert on the
/// mode without consuming the app. `Debug` is written by hand rather than
/// derived: the struct holds an entire build log, and a derived `Debug` would
/// put every line of it into the failure message of any assertion that ever
/// mentions the mode — which is exactly the assertion most likely to fail.
#[derive(Clone)]
pub struct OutputView {
    pub id: String,
    pub command: String,
    /// Lines read so far, oldest first.
    rows: Vec<String>,
    /// Text after the last newline, held until its line is finished.
    ///
    /// A read can stop mid-line. Emitting the fragment would show `Compilin` and
    /// then `g serde v0.1` as two lines, which reads as two facts about a build
    /// when there was one.
    partial: String,
    /// Set by a `\r` that ended a read, so the next one can say what followed it.
    ///
    /// Undecided on purpose. Windows writes `\r\n` and a progress bar writes a
    /// bare `\r`; both land in the same file, and the `\n` that tells them apart
    /// may not have arrived yet. Guessing here loses either a line or a break.
    pending_cr: bool,
    /// Bytes already read from the spool file.
    ///
    /// A byte offset rather than a line count: the file grows underneath us, and
    /// lines are not a unit that can be resumed from.
    cursor: u64,
    /// Lines dropped off the front to stay within `MAX_ROWS`.
    dropped: usize,
    /// True while pinned to the end of the output.
    ///
    /// A flag rather than a scroll position, because "the user has scrolled
    /// back" and "the user is at line 412" are different questions and only the
    /// first one decides whether new output should move them.
    following: bool,
    /// First visible row. Only meaningful when not following.
    scroll: usize,
    pub viewport: usize,
    /// Where the job got to. `None` while it is still running.
    pub outcome: Option<Outcome>,
    /// Bytes still waiting behind the last read.
    pub behind: u64,
    /// Set when the job has aged out of the registry.
    pub gone: bool,
}

impl std::fmt::Debug for OutputView {
    /// Shape, not content.
    ///
    /// The point of the output is that it is large; printing it in a failure
    /// message would bury the assertion that actually failed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputView")
            .field("id", &self.id)
            .field("command", &self.command)
            .field("rows", &self.rows.len())
            .field("dropped", &self.dropped)
            .field("following", &self.following)
            .field("outcome", &self.outcome)
            .field("gone", &self.gone)
            .finish_non_exhaustive()
    }
}

impl OutputView {
    /// Opens a view on a job, already showing what has been written.
    ///
    /// Starts at the end. Someone opening a running build wants the last thing
    /// it said, not the twelve-thousandth line from the top.
    #[must_use]
    pub fn open(job: &Job) -> Self {
        OutputView {
            id: job.id.clone(),
            command: job.command.clone(),
            rows: Vec::new(),
            partial: String::new(),
            pending_cr: false,
            cursor: 0,
            dropped: 0,
            following: true,
            scroll: 0,
            viewport: 20,
            outcome: (!job.running()).then_some(job.outcome),
            behind: job.bytes,
            gone: false,
        }
    }

    /// Folds freshly read output in.
    ///
    /// Pure, so the parsing is testable without a process and a file.
    pub fn ingest(&mut self, text: &str, cursor: u64) {
        let mut rest = text;

        // Resolve the `\r` the last read ended on, now that there is something
        // after it to decide with.
        if std::mem::take(&mut self.pending_cr) {
            match rest.strip_prefix('\n') {
                // `\r\n`: one break, and the held line is finished.
                Some(stripped) => {
                    self.push_line();
                    rest = stripped;
                }
                // A rewrite. The held text was the frame being overwritten.
                None => self.partial.clear(),
            }
        }

        while !rest.is_empty() {
            let Some(at) = rest.find(['\r', '\n']) else {
                self.partial.push_str(&strip_escapes(rest));
                break;
            };
            self.partial.push_str(&strip_escapes(&rest[..at]));
            let after = &rest[at + 1..];

            if rest.as_bytes()[at] == b'\n' {
                self.push_line();
                rest = after;
            } else if after.is_empty() {
                // Still undecided. Holding is the only safe move: clearing now
                // loses the line if a `\n` was coming, and keeping the break
                // puts a phantom blank line between two Windows lines.
                self.pending_cr = true;
                break;
            } else if after.as_bytes()[0] == b'\n' {
                self.push_line();
                rest = &after[1..];
            } else {
                // A bare `\r` rewrites the line. Progress bars are built on this,
                // and treating every rewrite as a line turns one percentage
                // into thousands.
                self.partial.clear();
                rest = after;
            }
        }
        self.cursor = cursor;
    }

    /// Commits whatever is buffered as a finished line.
    ///
    /// Called when a job ends: the last line of a build that did not end with a
    /// newline is still a line, and dropping it loses usually the only thing
    /// worth reading.
    pub fn flush(&mut self) {
        if !self.partial.is_empty() {
            self.push_line();
        }
        self.pending_cr = false;
    }

    fn push_line(&mut self) {
        self.rows.push(std::mem::take(&mut self.partial));
        if self.rows.len() > MAX_ROWS {
            let excess = self.rows.len() - MAX_ROWS;
            self.rows.drain(..excess);
            self.dropped += excess;
        }
    }

    #[must_use]
    pub fn lines(&self) -> &[String] {
        &self.rows
    }

    #[must_use]
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Lines dropped off the front to stay within `MAX_ROWS`.
    #[must_use]
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// The rows to draw, tail-first when following.
    #[must_use]
    pub fn visible(&self) -> &[String] {
        if self.following {
            let start = self.rows.len().saturating_sub(self.viewport);
            return &self.rows[start..];
        }
        let start = self.scroll.min(self.rows.len().saturating_sub(1));
        let end = (start + self.viewport).min(self.rows.len());
        &self.rows[start..end]
    }

    #[must_use]
    pub fn following(&self) -> bool {
        self.following
    }

    /// Moves the window, which stops it following.
    pub fn scroll_by(&mut self, delta: isize) {
        // Scrolling back while following has to start from where the window
        // *is*, not from `scroll`, which is meaningless while pinned to the end.
        // Reading from zero instead lands the user at the top of a long build
        // after one keypress, which is not "a little further back".
        let from = if self.following {
            self.rows.len().saturating_sub(self.viewport) as isize
        } else {
            self.scroll as isize
        };
        self.following = false;
        self.clamp_scroll(from + delta);
    }

    /// Reattaches to the end.
    pub fn follow(&mut self) {
        self.following = true;
        self.scroll = 0;
    }

    fn clamp_scroll(&mut self, wanted: isize) {
        let last = self.rows.len().saturating_sub(self.viewport) as isize;
        if wanted >= last {
            // Reaching the bottom reattaches, rather than leaving the user at the
            // end of the log watching it stop moving and having to guess why.
            self.following = true;
            self.scroll = 0;
            return;
        }
        self.scroll = wanted.max(0) as usize;
    }

    /// Reads whatever has been written since the last call.
    pub fn refresh(&mut self, result: Result<picogent_client::protocol::ShellChunk, String>) {
        let Ok(chunk) = result else {
            self.gone = true;
            return;
        };
        let finished = !chunk.outcome.is_running();
        self.ingest(&chunk.text, chunk.cursor);
        self.behind = chunk.remaining;
        if finished {
            self.outcome = Some(match chunk.outcome {
                picogent_client::protocol::ShellOutcome::Running => Outcome::Running,
                picogent_client::protocol::ShellOutcome::Exited(code) => Outcome::Exited(code),
                picogent_client::protocol::ShellOutcome::Killed => Outcome::Killed,
                picogent_client::protocol::ShellOutcome::Interrupted => Outcome::Interrupted,
            });
            self.flush();
        }
    }
}

/// Removes escape sequences, which would otherwise print as literal garbage.
///
/// Handles CSI (`ESC [ … final`) and OSC (`ESC ] … BEL` or `ESC … ESC \`),
/// which is what terminals actually emit. An unknown sequence is dropped rather
/// than guessed at: printing its digits as text is worse than losing them.
fn strip_escapes(text: &str) -> String {
    if !text.contains('\u{1b}') {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != 0x1b {
            // Copy one whole character: stepping bytes would split a multi-byte
            // character and panic on the slice boundary.
            let width = utf8_width(bytes[at]);
            let end = (at + width).min(bytes.len());
            out.push_str(&text[at..end]);
            at = end;
            continue;
        }
        match bytes.get(at + 1) {
            Some(b'[') => {
                let mut cursor = at + 2;
                while cursor < bytes.len() && !(0x40..=0x7e).contains(&bytes[cursor]) {
                    cursor += 1;
                }
                at = (cursor + 1).min(bytes.len());
            }
            Some(b']') => {
                let mut cursor = at + 2;
                while cursor < bytes.len() {
                    if bytes[cursor] == 0x07 {
                        at = cursor + 1;
                        break;
                    }
                    if bytes[cursor] == 0x1b && bytes.get(cursor + 1) == Some(&b'\\') {
                        at = cursor + 2;
                        break;
                    }
                    cursor += 1;
                }
                if cursor >= bytes.len() {
                    at = bytes.len();
                }
            }
            // A bare ESC begins a two-character escape sequence — `ESC c` (reset), `ESC =`,
            // the charset selects — so ESC and the byte after it go together. That byte is
            // always ASCII, which is what makes skipping it safe.
            //
            // A byte of 0x80 or above is not part of any escape sequence at all: it is the
            // start of a multi-byte character. Stepping over it used to leave the cursor on
            // a continuation byte, and the next slice panicked on the boundary. Only the
            // ESC is consumed there, so the character survives.
            _ => {
                at += match bytes.get(at + 1) {
                    Some(&byte) if byte < 0x80 => 2,
                    _ => 1,
                }
            }
        }
    }
    out
}

/// How many bytes the UTF-8 character starting with `first` occupies.
///
/// Continuation and invalid bytes report 1 so a bad sequence advances rather
/// than stalling the scan.
fn utf8_width(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> OutputView {
        OutputView {
            id: "sh_1".into(),
            command: "cargo build".into(),
            rows: Vec::new(),
            partial: String::new(),
            pending_cr: false,
            cursor: 0,
            dropped: 0,
            following: true,
            scroll: 0,
            viewport: 5,
            outcome: None,
            behind: 0,
            gone: false,
        }
    }

    /// The reader's whole reason for existing: you open a build and see it.
    #[test]
    fn reading_output_shows_it() {
        let mut view = view();
        view.ingest("Compiling neurust v0.1.0\nFinished in 4s\n", 42);
        assert_eq!(view.lines(), ["Compiling neurust v0.1.0", "Finished in 4s"]);
        assert_eq!(view.cursor, 42, "the cursor did not advance");
    }

    /// A read that lands mid-word must not show two lines. `Compilin` and
    /// `g serde` are one fact about a build, and rendering them as two lines is
    /// reading the display as the log.
    #[test]
    fn a_line_split_across_reads_stays_one_line() {
        let mut view = view();
        view.ingest("Compilin", 8);
        assert!(view.lines().is_empty(), "a fragment was shown as a finished line");
        view.ingest("g serde\n", 14);
        assert_eq!(view.lines(), ["Compiling serde"], "{:?}", view.lines());
    }

    /// The same byte must not be shown twice when the next read overlaps.
    #[test]
    fn a_second_read_appends_rather_than_repeats() {
        let mut view = view();
        view.ingest("one\ntwo\n", 8);
        view.ingest("three\n", 14);
        assert_eq!(view.lines(), ["one", "two", "three"]);
    }

    /// Windows writes `\r\n`; treating it as two breaks leaves a blank line
    /// between every real one.
    #[test]
    fn windows_line_endings_are_one_break() {
        let mut view = view();
        view.ingest("one\r\ntwo\r\n", 10);
        assert_eq!(view.lines(), ["one", "two"], "{:?}", view.lines());
    }

    /// A `\r\n` split across two reads is still one break.
    #[test]
    fn a_carriage_return_and_newline_split_across_reads_is_one_break() {
        let mut view = view();
        view.ingest("one\r", 4);
        view.ingest("\ntwo\n", 9);
        assert_eq!(view.lines(), ["one", "two"], "{:?}", view.lines());
    }

    /// Progress bars rewrite one line. Reading each rewrite as a line turns one
    /// percentage into thousands of lines, and the view's cap starts eating the
    /// build's actual output.
    #[test]
    fn a_progress_bar_rewriting_its_line_stays_one_line() {
        let mut view = view();
        view.ingest("Building [=>    ] 10%\rBuilding [===>  ] 50%\rBuilding [=====>] 90%\r", 70);
        assert!(view.lines().is_empty(), "a progress bar became lines: {:?}", view.lines());

        view.ingest("done\n", 75);
        // Three frames and a result, on one line. The rewrite *replaces* what
        // was there, which is what a terminal shows too — keeping every frame
        // would render a build's progress as hundreds of lines of noise.
        assert_eq!(view.lines(), ["done"], "{:?}", view.lines());
    }

    /// Colour codes print as literal garbage if they are not removed.
    #[test]
    fn colour_escapes_do_not_print_as_text() {
        let mut view = view();
        view.ingest("\u{1b}[0;32m   Compiling\u{1b}[0m serde\n", 40);
        assert_eq!(view.lines(), ["   Compiling serde"], "{:?}", view.lines());
    }

    /// Oscillating sequences — a terminal title, a hyperlink — are CSI's
    /// neighbour and appear in real build output.
    #[test]
    fn osc_sequences_are_removed_too() {
        let mut view = view();
        view.ingest("\u{1b}]0;build\u{7}error: no such file\u{1b}]8;;\u{7}\n", 40);
        assert_eq!(view.lines(), ["error: no such file"], "{:?}", view.lines());
    }

    /// Stripping must not corrupt the characters around it. Copying bytes instead
    /// of characters would split a multi-byte character and panic.
    #[test]
    fn stripping_keeps_multi_byte_characters_intact() {
        let mut view = view();
        view.ingest("\u{1b}[31merror: café ✓ 日本語\u{1b}[0m\n", 60);
        assert_eq!(view.lines(), ["error: café ✓ 日本語"], "{:?}", view.lines());
    }

    /// A job that never ends a line still has a last line, and it is usually the
    /// one worth reading.
    #[test]
    fn a_job_that_ends_mid_line_still_shows_that_line() {
        let mut view = view();
        view.ingest("error[E0433]: failed to resolve", 27);
        assert!(view.lines().is_empty(), "the unterminated line was shown early");
        view.flush();
        assert_eq!(view.lines(), ["error[E0433]: failed to resolve"]);
    }

    /// Nothing may grow without bound. A `yes` in a background job would
    /// otherwise take the process down for memory, in a view opened to watch a
    /// build.
    #[test]
    fn output_is_capped_and_says_so() {
        let mut view = view();
        // Distinct lines, so which end survived is actually checkable. A flood
        // of identical `line`s would pass with either end kept.
        let flood: String = (0..MAX_ROWS + 500).map(|n| format!("line {n}\n")).collect();
        view.ingest(&flood, flood.len() as u64);
        assert_eq!(view.lines().len(), MAX_ROWS, "the cap was not applied");
        assert_eq!(view.dropped(), 500, "dropped lines were not counted: {}", view.dropped());
        assert_eq!(view.lines()[0], "line 500", "the wrong end was kept");
        assert_eq!(
            view.lines()[MAX_ROWS - 1],
            format!("line {}", MAX_ROWS + 499),
            "the newest line was dropped"
        );
    }

    /// Opening a running build wants the last thing it said.
    #[test]
    fn an_open_view_starts_at_the_end() {
        let mut view = view();
        let text = (0..50).map(|n| format!("line {n}\n")).collect::<String>();
        view.ingest(&text, text.len() as u64);
        assert!(view.following(), "a fresh view is not following");
        assert_eq!(
            view.visible().last().map(String::as_str),
            Some("line 49"),
            "the newest line is not on screen"
        );
    }

    /// Scrolling back must stop the window following, or the next line the build
    /// prints yanks the user away from what they were reading.
    #[test]
    fn scrolling_back_stops_following() {
        let mut view = view();
        let text = (0..50).map(|n| format!("line {n}\n")).collect::<String>();
        view.ingest(&text, text.len() as u64);

        view.scroll_by(-10);
        assert!(!view.following(), "scrolling back still follows");
        assert_eq!(view.visible().first().map(String::as_str), Some("line 35"));

        view.ingest("line 50\n", 400);
        assert_eq!(
            view.visible().first().map(String::as_str),
            Some("line 35"),
            "new output moved the window while the user was reading back"
        );
    }

    /// And reattaching has to work, or there is no way back to live output.
    #[test]
    fn following_returns_to_the_end() {
        let mut view = view();
        let text = (0..50).map(|n| format!("line {n}\n")).collect::<String>();
        view.ingest(&text, text.len() as u64);
        view.scroll_by(-20);
        view.follow();
        assert!(view.following());
        assert_eq!(view.visible().last().map(String::as_str), Some("line 49"));
    }

    /// Scrolling to the very bottom reattaches. Leaving the user parked at the
    /// last line, watching it stop moving, is a worse failure than either
    /// scrolling or following.
    #[test]
    fn scrolling_to_the_bottom_reattaches() {
        let mut view = view();
        let text = (0..50).map(|n| format!("line {n}\n")).collect::<String>();
        view.ingest(&text, text.len() as u64);
        view.scroll_by(-3);
        view.scroll_by(3);
        assert!(view.following(), "reaching the bottom did not reattach");
    }

    /// Neither end is a place you can scroll past.
    #[test]
    fn scrolling_stops_at_both_ends() {
        let mut view = view();
        let text = (0..3).map(|n| format!("line {n}\n")).collect::<String>();
        view.ingest(&text, text.len() as u64);
        view.scroll_by(-100);
        view.following = false;
        assert_eq!(view.scroll, 0, "scrolled above the first line");
        view.scroll_by(100);
        assert!(view.following(), "scrolled below the last line");
    }

    /// A viewer on an empty job must not claim there was no output.
    #[test]
    fn nothing_read_yet_is_not_the_same_as_nothing_produced() {
        let view = view();
        assert!(view.lines().is_empty());
        assert_eq!(view.cursor, 0);
        assert!(view.outcome.is_none(), "a job that never reported has no outcome to show");
    }
}
