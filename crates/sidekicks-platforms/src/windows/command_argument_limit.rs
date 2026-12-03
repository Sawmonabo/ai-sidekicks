//! The bound on one argument a program starts with on Windows, from the command line's length.

use std::io;

use crate::path::rules::windows::command_line::COMMAND_LINE_UNITS;

// The most UTF-8 bytes one UTF-16 unit stands for: U+0800 to U+FFFF take 3 bytes in one unit, and
// a surrogate pair 4 bytes in two.
const UTF8_BYTES_PER_UNIT: usize = 3;

/// A bound in bytes that no single argument a program can start with reaches: 32,767 UTF-16 units
/// at 3 UTF-8 bytes each, since an argument of that many bytes needs at least the whole command
/// line. Never fails.
pub fn read_command_argument_limit() -> io::Result<usize> {
    Ok(COMMAND_LINE_UNITS * UTF8_BYTES_PER_UNIT)
}
