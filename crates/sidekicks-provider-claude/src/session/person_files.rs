//! The person's own Claude Code files as a process on an account's config folder names them. That
//! folder holds a copy of the person's settings file and a link to, or a one-line import of, their
//! `CLAUDE.md`, and Claude Code names each by its place in the folder it runs on; a row the daemon
//! shows names the person's own file instead.

use std::path::{Path, PathBuf};

use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;

/// The spelling the provider reports for a file that the daemon reads over a distribution share.
pub(crate) fn provider_path(path: &Path) -> PathBuf {
    sidekicks_platforms::distribution_of(path)
        .map_or_else(|| path.to_owned(), |file| file.linux_path.into())
}

// The person's own memory file, at the top of a config folder.
const CLAUDE_USER_MEMORY_FILE: &str = "CLAUDE.md";

/// The config folder a process runs on and the person's own settings file, whose folder holds the
/// files that config folder stands in for.
#[derive(Clone, Copy)]
pub(crate) struct ClaudePersonFiles<'a> {
    /// The config folder the process runs on.
    pub(crate) config_folder: &'a Path,
    /// The person's own user settings file.
    pub(crate) person_settings_file: &'a Path,
}

impl ClaudePersonFiles<'_> {
    /// The account's home the process runs on, whose settings file is a copy of the person's own;
    /// `None` where the process runs on the person's own config folder.
    pub(crate) fn account_home(&self) -> Option<&Path> {
        (self.config_folder.join(CLAUDE_USER_SETTINGS_FILE) != self.person_settings_file)
            .then_some(self.config_folder)
    }

    /// The file Claude Code named as `reported`: the person's own where it is the config folder's
    /// settings file or `CLAUDE.md`, which stand in for theirs, else as named.
    pub(crate) fn name_as_person(&self, reported: &str) -> String {
        let reported_path = Path::new(reported);
        [CLAUDE_USER_SETTINGS_FILE, CLAUDE_USER_MEMORY_FILE]
            .into_iter()
            .find(|name| reported_path == provider_path(&self.config_folder.join(name)))
            .map_or_else(
                || reported.to_owned(),
                |name| {
                    provider_path(&self.person_settings_file.with_file_name(name))
                        .to_string_lossy()
                        .into_owned()
                },
            )
    }
}
