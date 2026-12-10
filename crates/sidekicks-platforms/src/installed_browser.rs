//! The installed Chrome or Edge the background browser runs, found at its stable channel's path.

use std::path::PathBuf;

/// The stable channels' programs on macOS, Chrome first.
#[cfg(target_os = "macos")]
const CHANNEL_PROGRAMS: [&str; 2] = [
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
];

/// The program of the first installed Chrome, then Edge, at its stable channel's path; `None` when
/// neither is installed. Blocks on the file checks.
#[cfg(target_os = "macos")]
pub fn find_installed_browser() -> Option<PathBuf> {
    CHANNEL_PROGRAMS
        .into_iter()
        .map(PathBuf::from)
        .find(|program| program.is_file())
}

/// The installed browser's program: `None` here, where no reader exists yet, so the headless host
/// takes the fetched browser. Never fails.
#[cfg(not(target_os = "macos"))]
pub fn find_installed_browser() -> Option<PathBuf> {
    None
}
