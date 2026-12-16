//! Terminal output with no filtering or screen callbacks.

use alacritty_terminal::event::EventListener;

use crate::{OutputFilter, ScreenListener};

/// Keeps every byte of the output.
pub struct KeepAllOutput;

/// A screen-copy listener that hears nothing and answers nothing.
#[derive(Clone)]
pub struct NoListener;

impl OutputFilter for KeepAllOutput {
    fn filter(&mut self, chunk: &[u8], kept: &mut Vec<u8>) {
        kept.extend_from_slice(chunk);
    }

    fn finish(&mut self, _kept: &mut Vec<u8>) {}
}

impl EventListener for NoListener {}

impl ScreenListener for NoListener {
    const KEEPS_SCREEN: bool = false;
    fn find_questions(&mut self, _output: &[u8], _ends: &mut Vec<usize>) {}

    fn answer_question(&mut self) {}
}
