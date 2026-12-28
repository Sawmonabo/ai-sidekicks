//! A command's terminal image, without the prompt, command echo or replies to terminal queries.

use alacritty_terminal::Term;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::Config;
use alacritty_terminal::term::cell::Flags;
use vte::ansi::Processor;

use crate::raw::NoListener;
use crate::screen::TerminalSize;
use crate::scrollback::{SCROLLBACK_WINDOW_BYTES, ScrollbackWindow};

const HISTORY_LINES: usize = 1_000;

/// A terminal scoped to the marks of one command. Lines scrolled off the grid move into the
/// same byte budget as a terminal's scrollback, dropping the oldest complete lines first.
pub struct CommandOutput {
    term: Term<NoListener>,
    parser: Processor,
    lines: ScrollbackWindow,
    dropped_bytes: usize,
    printed_bytes: u64,
    reported: usize,
    partial_line: String,
}

impl CommandOutput {
    /// A blank copy at the shell's current size.
    pub fn new(rows: u16, columns: u16) -> Self {
        let config = Config {
            scrolling_history: HISTORY_LINES,
            ..Config::default()
        };
        Self {
            term: Term::new(config, &TerminalSize { rows, columns }, NoListener),
            parser: Processor::new(),
            lines: ScrollbackWindow::new(),
            dropped_bytes: 0,
            printed_bytes: 0,
            reported: 0,
            partial_line: String::new(),
        }
    }

    /// Draws a chunk between the command's start and end marks.
    pub fn push(&mut self, bytes: &[u8]) {
        self.printed_bytes += u64::try_from(bytes.len()).expect("the read fits");
        for chunk in bytes.chunks(HISTORY_LINES / 2) {
            self.parser.advance(&mut self.term, chunk);
            if self.parser.sync_timeout().sync_timeout().is_some() {
                self.parser.stop_sync(&mut self.term);
            }
            if self.term.history_size() >= HISTORY_LINES / 2 {
                self.save_history();
            }
        }
    }

    /// Follows the size of the terminal the command is actually drawing into.
    pub fn resize(&mut self, rows: u16, columns: u16) {
        self.term.resize(TerminalSize { rows, columns });
    }

    /// The retained rendered text, and the part since the preceding answer. A redrawn partial
    /// line replaces the one already reported.
    pub fn read(&mut self) -> CommandOutputRead {
        self.save_history();
        let visible = self.term.bounds_to_string(
            Point::new(Line(0), Column(0)),
            Point::new(self.term.bottommost_line(), self.term.last_column()),
        );
        let mut text = String::from_utf8(self.lines.read()).expect("rendered lines are UTF-8");
        text.push_str(visible.trim_end_matches('\n'));
        let mut dropped = self.dropped_bytes;
        if text.len() > SCROLLBACK_WINDOW_BYTES {
            let cut = text.ceil_char_boundary(text.len() - SCROLLBACK_WINDOW_BYTES);
            let start = if text[..cut].ends_with('\n') {
                cut
            } else {
                text[cut..].find('\n').map_or(cut, |end| cut + end + 1)
            };
            text.drain(..start);
            dropped += start;
        }
        let mut offset = self.reported.saturating_sub(dropped);
        let mut lost = dropped > self.reported + self.partial_line.len();
        if let Some(tail) = text.get(offset..) {
            // A long partial line can itself scroll out between answers.
            if let Some(reported) = self
                .partial_line
                .get(dropped.saturating_sub(self.reported)..)
                && !reported.is_empty()
                && let Some(rest) = tail.strip_prefix(reported)
            {
                offset += reported.len() + usize::from(rest.starts_with('\n'));
            }
        } else {
            offset = 0;
            lost = true;
        }
        let split = text.rfind('\n').map_or(0, |index| index + 1);
        self.reported = dropped + split;
        text[split..].clone_into(&mut self.partial_line);
        CommandOutputRead {
            text,
            offset,
            lost,
            printed_bytes: self.printed_bytes,
        }
    }

    fn save_history(&mut self) {
        let first = self.term.topmost_line();
        if first.0 == 0 {
            return;
        }
        let mut text = self.term.bounds_to_string(
            Point::new(first, Column(0)),
            Point::new(Line(-1), self.term.last_column()),
        );
        let last = Point::new(Line(-1), self.term.last_column());
        if !self.term.grid()[last].flags.contains(Flags::WRAPLINE) {
            text.push('\n');
        }
        self.term.grid_mut().clear_history();
        let bytes = self.lines.byte_count() + text.len();
        self.lines.append(text.into());
        self.dropped_bytes += bytes - self.lines.byte_count();
    }
}

/// A bounded view of a command's rendered output and the cursor of its preceding answer.
pub struct CommandOutputRead {
    /// The text the transcript stores.
    pub text: String,
    /// Where the new text starts in bytes.
    pub offset: usize,
    /// Whether the oldest lines since the previous answer rolled out of the window.
    pub lost: bool,
    /// Number of bytes received from the terminal.
    pub printed_bytes: u64,
}
