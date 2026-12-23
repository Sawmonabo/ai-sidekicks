//! Formatting operating system errors for display.

use std::io;

/// The system's own error message without the numeric suffix Rust appends for diagnostics.
pub fn system_error_text(error: &io::Error) -> String {
    let mut text = error.to_string();
    if let Some(code) = error.raw_os_error()
        && let Some(words) = text.strip_suffix(&format!(" (os error {code})"))
    {
        text.truncate(words.len());
    }
    text
}
