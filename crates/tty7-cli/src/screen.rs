//! Turning a captured pane back into text.
//!
//! `tty7 capture` hands back what the daemon stored: the PTY's bytes, escapes
//! and all. Recovering the text from that is a terminal's job, not a regex's.
//! A stripper that deletes `ESC[`-sequences gets the easy 90% and then lies
//! about the rest, because the information it needs was never in the byte
//! stream to begin with — it is in the grid those bytes drive:
//!
//! - **Wrapping.** A shell writing 200 characters into a 203-column pane emits
//!   200 characters and no newline. At 120 columns the same bytes are two
//!   display rows of one logical line. Only the grid knows which, via
//!   `WRAPLINE`, and `bounds_to_string` honours it — so a wrapped line comes
//!   back joined instead of split at an invented newline.
//! - **Overwriting.** `\r` means "back to column 0", and what follows replaces
//!   what was there. A stripper can only guess (turning it into a newline, which
//!   is why a syntax-highlighting shell used to read as `eecho …echo`). Replayed
//!   through a grid, the cell simply holds the last thing written to it.
//! - **Cursor addressing.** `ESC[5;80H` puts text somewhere specific. Delete the
//!   escape and the text lands wherever the previous character left off.
//! - **Width.** A wide char owns two cells and its spacer must not become a
//!   second character; combining marks belong to the cell they modify.
//!
//! So this parses, using the same crate and rev the GUI renders panes with —
//! meaning `capture --plain` and the window agree about what a pane says.

use std::time::Duration;

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Processor, Timeout};
use tty7_core::daemon::protocol::WinSize;

use crate::backend::CaptureSegment;

/// What `Term` needs to know about the grid it is filling.
struct GridSize {
    cols: usize,
    rows: usize,
}

impl GridSize {
    fn of(size: WinSize) -> GridSize {
        // A zero-sized grid panics inside alacritty's index arithmetic, and a
        // server that never sent a size leaves us with whatever the caller
        // guessed — so clamp rather than trust.
        GridSize {
            cols: (size.cols as usize).max(1),
            rows: (size.rows as usize).max(1),
        }
    }
}

impl alacritty_terminal::grid::Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Replay every segment through a grid of its own size and join the results.
///
/// Each segment gets its own `Term` because a segment exists precisely because
/// the pane was a different size then; feeding them all to one grid would
/// re-wrap the older output at the newest width.
pub fn render(segments: &[CaptureSegment]) -> String {
    let mut out = String::new();
    for segment in segments {
        let text = render_segment(segment.size, &segment.bytes);
        if text.is_empty() {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&text);
    }
    out
}

/// How many rows may lie above the screen before they are made into text, and
/// how much is read between two looks at how many there are. Alacritty keeps a
/// thousand rows to use again. Past that it lets go of what is taken, and
/// makes every row anew.
const TAKE_AT: usize = 500;
const CHUNK: usize = 256;

/// The scrollback is output this segment pushed off its own screen, and all of
/// it is wanted: dropping what scrolled away would answer a different question
/// than the raw form does. Kept as rows it would be out of proportion to the
/// output, since the shortest line takes a whole row of cells, so it becomes
/// text as it comes. A row is final once it is up there; only all of them can
/// go at once, when the program clears the scrollback.
fn render_segment(size: WinSize, bytes: &[u8]) -> String {
    let size = GridSize::of(size);
    let config = Config {
        // No byte moves more than a screenful up, so this is never full. Rows
        // take memory only once they are there.
        scrolling_history: bytes.len().saturating_mul(size.rows).max(1),
        ..Config::default()
    };
    let limit = config.scrolling_history;
    let mut term = Term::new(config, &size, VoidListener);
    let mut parser: Processor<AtOnce> = Processor::new();
    let mut taken = String::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (chunk, after) = rest.split_at(chunk_of(rest));
        rest = after;
        parser.advance(&mut term, chunk);
        // The other screen has no scrollback, and this one's stands still.
        if term.mode().contains(TermMode::ALT_SCREEN) {
            continue;
        }
        if !starts_with_a_mark(&term) {
            taken.clear();
        }
        if term.history_size() >= TAKE_AT {
            take_scrollback(&mut term, &mut taken, limit);
        }
    }

    if term.mode().contains(TermMode::ALT_SCREEN) || !starts_with_a_mark(&term) {
        taken.clear();
    }
    let end = Point::new(term.bottommost_line(), term.last_column());
    taken.push_str(&term.bounds_to_string(first_row(&term), end));
    trim_blank_edges(&taken)
}

/// How much of `bytes` to read now. Not up to the middle of a character: vte
/// 0.15 can lose what follows one that comes in two parts.
fn chunk_of(bytes: &[u8]) -> usize {
    let goes_on = |at: &usize| bytes.get(*at).is_some_and(|byte| byte & 0xc0 == 0x80);
    let end = CHUNK.min(bytes.len());
    // Four bytes at most make one, and whatever else is there is not text.
    (end - 3.min(end - 1)..=end)
        .rev()
        .find(|at| !goes_on(at))
        .unwrap_or(end)
}

/// No program can print it into a cell.
const MARK: char = '\n';

/// Whether the oldest row is the one that [`take_scrollback`] left behind. It
/// is until the scrollback is cleared, and what was taken goes with it.
fn starts_with_a_mark(term: &Term<VoidListener>) -> bool {
    term.grid()[term.topmost_line()][Column(0)].c == MARK
}

/// The start of what has not been taken.
fn first_row(term: &Term<VoidListener>) -> Point {
    let marked = starts_with_a_mark(term) as i32;
    Point::new(term.topmost_line() + marked, Column(0))
}

/// Moves what is above the screen to the end of `text`, but for one row that
/// says so.
fn take_scrollback(term: &mut Term<VoidListener>, text: &mut String, limit: usize) {
    let newest = Line(-1);
    let end = Point::new(newest, term.last_column());
    text.push_str(&term.bounds_to_string(first_row(term), end));
    let flags = term.grid()[newest][end.column].flags;
    // A wide character that did not fit in the last row it is asked for is
    // added to it, though here it comes with the next.
    if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) && term.columns() >= 2 {
        text.pop();
    }
    if !flags.contains(Flags::WRAPLINE) {
        text.push('\n');
    }
    let grid = term.grid_mut();
    grid.update_history(1);
    grid.update_history(limit);
    grid[newest][Column(0)].c = MARK;
}

/// A synchronized update keeps a half-drawn screen from being shown. Nobody
/// looks before the end here, and one that never ends must not hold back what
/// came after it.
#[derive(Default)]
struct AtOnce;

impl Timeout for AtOnce {
    fn set_timeout(&mut self, _: Duration) {}
    fn clear_timeout(&mut self) {}
    fn pending_timeout(&self) -> bool {
        false
    }
}

/// Drop the blank lines a rectangle leaves at either end of the text.
///
/// A grid is a fixed rectangle, so the rows under the last line of output are
/// real blank cells — 20 of them after a shell prompt, which is padding, not
/// content. The top gets them too: `ESC[2J` scrolls the screen into history, so
/// a TUI that clears before drawing starts its capture with blank history lines.
///
/// Blank lines *between* output are content and stay. So does the indentation of
/// a line the app positioned — only whole empty rows at the edges go.
fn trim_blank_edges(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let blank = |line: &&str| line.trim().is_empty();
    let Some(first) = lines.iter().position(|l| !blank(l)) else {
        return String::new();
    };
    let last = lines
        .iter()
        .rposition(|l| !blank(l))
        .expect("a non-blank line was just found");
    lines[first..=last].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(cols: u16, rows: u16) -> WinSize {
        WinSize {
            cols,
            rows,
            cell_w: 8,
            cell_h: 16,
        }
    }

    fn plain(cols: u16, rows: u16, bytes: &str) -> String {
        render(&[CaptureSegment {
            size: size(cols, rows),
            bytes: bytes.as_bytes().to_vec(),
        }])
    }

    #[test]
    fn colour_and_cursor_escapes_leave_no_trace() {
        let text = plain(40, 5, "\x1b[01;32mhello\x1b[0m \x1b[36mworld\x1b[00m\r\n");
        assert_eq!(text, "hello world");
    }

    #[test]
    fn osc_titles_and_shell_integration_marks_are_not_output() {
        // The prompt marks a real shell emits around every command. None of it
        // is text the user ever saw.
        let text = plain(
            40,
            5,
            "\x1b]2;thomas@box:/tmp\x07\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\
             \x1b]133;C\x07a.txt\r\n\x1b]133;D;0\x07",
        );
        assert_eq!(text, "$ ls\na.txt");
    }

    #[test]
    fn a_wrapped_line_comes_back_as_one_line() {
        // 30 characters into a 10-column pane: the terminal wrapped it across
        // three rows, but the shell wrote one line and that is what it is. A
        // stripper cannot tell this from three real lines.
        let text = plain(10, 6, &"x".repeat(30));
        assert_eq!(text, "x".repeat(30));
        assert!(!text.contains('\n'), "a wrap is not a newline: {text:?}");
    }

    #[test]
    fn a_real_newline_still_breaks_the_line() {
        let text = plain(10, 6, "one\r\ntwo\r\n");
        assert_eq!(text, "one\ntwo");
    }

    #[test]
    fn a_carriage_return_overwrites_instead_of_breaking() {
        // What a progress bar does. The user saw "100%", never "10%".
        let text = plain(20, 4, "10%\r50%\r100%\r\n");
        assert_eq!(text, "100%");
    }

    #[test]
    fn a_redrawn_line_reads_as_its_final_state() {
        // zsh-syntax-highlighting rewrites the line it is echoing, which is why
        // a regex stripper produces "eecho …echo". The grid holds one copy.
        let text = plain(30, 4, "echo hi\x1b[7D\x1b[32mecho\x1b[39m\x1b[3C\r\nhi\r\n");
        assert_eq!(text, "echo hi\nhi");
    }

    #[test]
    fn cursor_addressing_puts_text_where_it_was_addressed() {
        // A TUI drawing at absolute positions. Strip the escapes and the two
        // words collide; replay them and they are on different rows.
        let text = plain(20, 4, "\x1b[2J\x1b[1;1Htop\x1b[3;5Hdeep");
        assert_eq!(text, "top\n\n    deep");
    }

    #[test]
    fn wide_characters_keep_one_cell_pair_and_one_character() {
        let text = plain(20, 3, "宽宽 ok\r\n");
        assert_eq!(text, "宽宽 ok");
    }

    #[test]
    fn combining_marks_stay_with_the_cell_they_modify() {
        let text = plain(20, 3, "e\u{0301}cole\r\n");
        assert_eq!(text, "e\u{0301}cole");
    }

    #[test]
    fn the_blank_rows_under_the_output_are_dropped_but_gaps_are_kept() {
        let text = plain(20, 24, "first\r\n\r\nthird\r\n");
        assert_eq!(
            text, "first\n\nthird",
            "a blank line between output is content; the 20 rows after it are not"
        );
    }

    #[test]
    fn an_empty_capture_renders_to_nothing() {
        assert_eq!(plain(20, 5, ""), "");
        assert_eq!(render(&[]), "");
    }

    #[test]
    fn each_segment_is_replayed_at_its_own_width() {
        // The pane was 10 columns wide, then 40. Wrapping the older segment at
        // the newer width — or the reverse — would split or join the wrong line.
        let text = render(&[
            CaptureSegment {
                size: size(10, 4),
                bytes: "y".repeat(15).into_bytes(),
            },
            CaptureSegment {
                size: size(40, 4),
                bytes: b"after the resize\r\n".to_vec(),
            },
        ]);
        assert_eq!(text, format!("{}\nafter the resize", "y".repeat(15)));
    }

    #[test]
    fn invalid_utf8_does_not_derail_the_parse() {
        let text = render(&[CaptureSegment {
            size: size(20, 4),
            bytes: b"ok \xff\xfe done\r\n".to_vec(),
        }]);
        assert!(text.starts_with("ok "), "{text:?}");
        assert!(text.ends_with("done"), "{text:?}");
    }

    /// `n` lines that can be told apart.
    fn lines(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\r\n")).collect()
    }

    #[test]
    fn output_of_many_lines_is_there_from_the_first_to_the_last() {
        let text = plain(80, 24, &lines(20_000));
        assert_eq!(text.lines().count(), 20_000);
        assert!(text.lines().eq((1..=20_000).map(|i| format!("line {i}"))));
    }

    #[test]
    fn one_line_longer_than_any_scrollback_stays_one_line() {
        let long = "0123456789".repeat(40_000);
        assert_eq!(plain(20, 5, &long), long);
        // In an odd number of columns every row ends a cell early.
        let wide = "宽".repeat(40_000);
        assert_eq!(plain(21, 5, &wide), wide);
    }

    #[test]
    fn a_program_that_clears_the_scrollback_leaves_only_what_came_after() {
        for clear in ["\x1b[H\x1b[2J\x1b[3J", "\x1bc"] {
            let text = plain(80, 24, &format!("{}{clear}after\r\n", lines(5_000)));
            assert_eq!(text, "after", "{clear:?}");
        }
    }

    #[test]
    fn a_full_screen_program_does_not_cost_the_lines_before_it() {
        let vim = "\x1b[?1049h~\r\n~\r\n";
        let text = plain(80, 24, &format!("{}{vim}\x1b[?1049lafter", lines(5_000)));
        assert_eq!(text.lines().count(), 5_001);
        assert!(text.starts_with("line 1\n") && text.ends_with("line 5000\nafter"));
        // While it runs, its screen is what the pane shows.
        assert_eq!(plain(80, 24, &format!("{}{vim}", lines(5_000))), "~\n~");
    }

    #[test]
    fn a_synchronized_update_that_never_ends_holds_nothing_back() {
        let text = plain(80, 24, &format!("a\r\n\x1b[?2026h{}", lines(3)));
        assert_eq!(text, "a\nline 1\nline 2\nline 3");
    }

    /// What a grid that keeps every row says.
    fn with_every_row(size: WinSize, bytes: &[u8]) -> String {
        let size = GridSize::of(size);
        let config = Config {
            scrolling_history: 1_000_000,
            ..Config::default()
        };
        let mut term = Term::new(config, &size, VoidListener);
        Processor::<AtOnce>::new().advance(&mut term, bytes);
        let start = Point::new(term.topmost_line(), Column(0));
        let end = Point::new(term.bottommost_line(), term.last_column());
        trim_blank_edges(&term.bounds_to_string(start, end))
    }

    #[test]
    fn taking_the_scrollback_along_the_way_changes_nothing() {
        let mut taken = 0;
        for seed in 1..=40u64 {
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut below = |n: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % n) as usize
            };
            let size = size([7, 20, 33][below(3)], [1, 5, 12][below(3)]);
            let mut bytes = String::new();
            for i in 0..9_000 {
                match below(400) {
                    0..150 => bytes.push_str(&format!("{i} said\r\n")),
                    150..200 => bytes.push_str("\r\n"),
                    200..260 => bytes.push_str(&"宽e\u{301}x".repeat(below(30))),
                    260..300 => bytes.push_str(&"long ".repeat(below(20))),
                    300..320 => bytes.push_str("\t|"),
                    320..340 => bytes.push_str("\rover"),
                    340..350 => bytes.push_str("\x1b[2A"),
                    350..360 => bytes.push_str("\x1b[3;2H"),
                    360..370 => bytes.push_str("\x1b[2S"),
                    370..380 => bytes.push_str("\x1b[2J"),
                    380..385 => bytes.push_str("\x1b[2;4r"),
                    385..391 => bytes.push_str("\x1b[r"),
                    391 => bytes.push_str("\x1b[?1049h"),
                    392..398 => bytes.push_str("\x1b[?1049l"),
                    398 => bytes.push_str("\x1b[?2026h"),
                    _ if below(30) == 0 => bytes.push_str(["\x1b[3J", "\x1bc"][below(2)]),
                    _ => {}
                }
            }
            if below(4) > 0 {
                bytes.push_str("\x1b[?1049l");
            }
            let whole = with_every_row(size, bytes.as_bytes());
            taken += whole.lines().count() / TAKE_AT;
            let text = render_segment(size, bytes.as_bytes());
            assert!(text == whole, "seed {seed}, {size:?}");
        }
        assert!(taken > 40, "too little of it ever left the screen: {taken}");
    }
}
