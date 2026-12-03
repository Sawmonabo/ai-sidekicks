//! The terminal crate's one integration binary.

use sidekicks_terminal::{OutputFilter, ScreenListener};

mod helpers;
mod pause;
mod signal_keys;
mod spawn;

#[path = "../../src/test_support.rs"]
pub mod test_support;
