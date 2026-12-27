//! The folders the person's own settings, or their administrator's, add to a session beyond its
//! worktree, as Claude Code reports them: the `permissions.additionalDirectories` and
//! `sandbox.filesystem.allowWrite` entries of the `userSettings` and `policySettings` sources of
//! its `get_settings` answer, never `effective`, which also holds a repository's own entries. They
//! are read after `initialize`, at each later permissions send and after a settings file's change,
//! and each reading that changes them is written on the session's record. Every entry is reported
//! as written, with its list's reach. Until the daemon reads Claude Code's own resolved list, it
//! places an entry itself only where the placement is plain: an absolute path, a `~/` path in the
//! process's home, and a `./` or bare path in a user settings `allowWrite`, in the process's config
//! folder, as Claude Code's sandbox path prefixes read. A placed entry inside the worktree adds
//! nothing, and only a placed working folder is granted the file tools. Any other entry, such as a
//! relative `additionalDirectories` entry or one holding a wildcard or a `..` step, is reported
//! unplaced, with a warning when the list it is in changes, and granted nothing, since a grant on
//! a misplaced folder would let the session's commands write in the wrong one.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::controls::events::{
    SessionAddedFolder, SessionAddedFolderReach, SessionAddedFoldersChangedPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::delivery_dispatch::dispatch_delivery;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::run::delivery::{InboundDelivery, SessionScopedRow};
use tokio::sync::Mutex;

use crate::delivery::claude_delivery_origin;
use crate::session::errors::ClaudeSessionError;
use crate::session::settings_file::find_claude_setting;
use crate::session::transport::control::{
    ClaudeSettingsReply, POLICY_SETTINGS_SOURCE, USER_SETTINGS_SOURCE,
};
use crate::spawn::environment::{claude_config_folder, claude_home_places};

// Each list a source's settings add folders in, by its key path, and what writes there.
const ADDED_FOLDER_LISTS: [(&[&str], SessionAddedFolderReach); 2] = [
    (
        &["permissions", "additionalDirectories"],
        SessionAddedFolderReach::FilesAndCommands,
    ),
    (
        &["sandbox", "filesystem", "allowWrite"],
        SessionAddedFolderReach::CommandsOnly,
    ),
];

/// Why the folders the person's settings add could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeAddedFoldersError {
    /// Claude Code refused or did not answer the settings read.
    #[error(transparent)]
    Session(#[from] ClaudeSessionError),
    /// The answer names its sources in a shape Claude Code does not write.
    #[error("Claude Code's settings answer holds {what} in a shape that could not be read")]
    Unreadable {
        /// What could not be read.
        what: &'static str,
    },
    /// An entry names a folder the session's record cannot carry.
    #[error("a folder the person's Claude Code settings add cannot be reported")]
    Path(#[source] TextError),
}

/// A folder the person's settings add, as the session's record shows it, with the place it names
/// where the daemon can place it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeAddedFolder {
    /// The folder as written, with its list's reach.
    pub(crate) folder: SessionAddedFolder,
    /// The place it names, absent where the daemon cannot place it.
    pub(crate) place: Option<PathBuf>,
    // The settings source that lists it.
    source: &'static str,
}

impl ClaudeAddedFolder {
    /// Whether the session's file tools are granted in the folder: a working folder the daemon
    /// placed.
    pub(crate) fn is_granted_file_tools(&self) -> bool {
        self.place.is_some() && self.folder.reach == SessionAddedFolderReach::FilesAndCommands
    }
}

/// Where a process resolves the folders its settings add: its working folders, which a folder
/// inside adds nothing to, its home and its config folder.
pub(crate) struct ClaudeAddedFolderPlaces<'a> {
    rules: PathRules,
    working_folders: &'a [PathBuf],
    home: Option<PathBuf>,
    config_folder: Option<PathBuf>,
}

/// The folders each session's record shows, as written there since the daemon started, and the
/// reports that change them.
pub(crate) struct ClaudeAddedFolderReports {
    dispatch: Arc<dyn InboundDispatch>,
    // Held across a report, so two writes never interleave; readings land in order because each
    // is read and reported holding its session's permission-send turn.
    shown: Mutex<HashMap<SessionId, Vec<SessionAddedFolder>>>,
}

/// One of the two sources that can extend a command's sandbox independently
/// of the repository. The provider reports each source in its own spelling.
pub(crate) struct ClaudeSandboxSource<'a> {
    /// The user's or administrator's source.
    pub(crate) name: &'static str,
    /// Settings for this source alone.
    pub(crate) settings: &'a Map<String, Value>,
}

/// Reads only the user's and administrator's settings from the live reply.
pub(crate) fn claude_sandbox_sources(
    reply: &ClaudeSettingsReply,
) -> Result<Vec<ClaudeSandboxSource<'_>>, ClaudeAddedFoldersError> {
    let unreadable = |what| ClaudeAddedFoldersError::Unreadable { what };
    let sources = reply
        .sources
        .as_ref()
        .and_then(Value::as_array)
        .ok_or(unreadable("its sources"))?;
    let mut trusted = Vec::new();
    for source in sources {
        let name = source
            .get("source")
            .and_then(Value::as_str)
            .ok_or(unreadable("a source's name"))?;
        let source_name = match name {
            USER_SETTINGS_SOURCE => USER_SETTINGS_SOURCE,
            POLICY_SETTINGS_SOURCE => POLICY_SETTINGS_SOURCE,
            _ => continue,
        };
        let settings = source
            .get("settings")
            .and_then(Value::as_object)
            .ok_or(unreadable("a source's settings"))?;
        trusted.push(ClaudeSandboxSource {
            name: source_name,
            settings,
        });
    }
    Ok(trusted)
}

/// Reads the folders `reply` says the person's own settings add beyond the working folders of
/// `places`, each as written: once for each place a placed entry names and once for each spelling
/// of an unplaced one, never a placed and an unplaced entry as one, at the wider reach where both
/// lists name it. Fails as the reply's sources,
/// or a list in the person's or the administrator's, are not in the shape Claude Code writes.
pub(crate) fn read_claude_added_folders(
    reply: &ClaudeSettingsReply,
    places: &ClaudeAddedFolderPlaces<'_>,
) -> Result<Vec<ClaudeAddedFolder>, ClaudeAddedFoldersError> {
    placed_claude_folders(claude_sandbox_sources(reply)?, places)
}

/// Applies the same placement rules when a command needs both the folders and
/// the remaining sandbox settings from a single provider reading.
pub(crate) fn placed_claude_folders(
    sources: Vec<ClaudeSandboxSource<'_>>,
    places: &ClaudeAddedFolderPlaces<'_>,
) -> Result<Vec<ClaudeAddedFolder>, ClaudeAddedFoldersError> {
    let unreadable = |what| ClaudeAddedFoldersError::Unreadable { what };
    let mut folders: Vec<ClaudeAddedFolder> = Vec::new();
    for ClaudeSandboxSource { name, settings } in sources {
        for (key_path, reach) in ADDED_FOLDER_LISTS {
            let Some(list) = find_claude_setting(settings, key_path) else {
                continue;
            };
            for entry in list.as_array().ok_or(unreadable("a folder list"))? {
                let entry = entry.as_str().ok_or(unreadable("a folder entry"))?;
                // An empty entry names no folder.
                if entry.is_empty() {
                    continue;
                }
                let place = places.resolve(entry, name, reach);
                // A placed entry in the worktree adds nothing.
                if place
                    .as_deref()
                    .is_some_and(|place| places.is_in_working_folder(place))
                {
                    continue;
                }
                let added = ClaudeAddedFolder {
                    folder: SessionAddedFolder {
                        path: FilesystemPath::new(entry.to_owned())
                            .map_err(ClaudeAddedFoldersError::Path)?,
                        reach,
                    },
                    place,
                    source: name,
                };
                let known = folders
                    .iter_mut()
                    .find(|known| match (&known.place, &added.place) {
                        (Some(known_place), Some(place)) => known_place == place,
                        (None, None) => known.folder.path == added.folder.path,
                        _ => false,
                    });
                match known {
                    // A working folder the sandbox also lists is still a working folder, shown as
                    // its working-folder entry spells it.
                    Some(known) => {
                        if known.folder.reach == SessionAddedFolderReach::CommandsOnly
                            && added.folder.reach == SessionAddedFolderReach::FilesAndCommands
                        {
                            *known = added;
                        }
                    }
                    None => folders.push(added),
                }
            }
        }
    }
    Ok(folders)
}

impl<'a> ClaudeAddedFolderPlaces<'a> {
    /// The places of a process started in `spawn_environment` on `working_folders`.
    pub(crate) fn of(
        working_folders: &'a [PathBuf],
        spawn_environment: &[(String, String)],
        rules: PathRules,
    ) -> Self {
        Self {
            rules,
            working_folders,
            home: claude_home_places(spawn_environment, rules)
                .map(|places| places.config_file_folder),
            config_folder: claude_config_folder(spawn_environment, rules),
        }
    }

    /// The place `entry` names in the list of `reach` in the settings of `source`, where the
    /// placement is plain, absent for other entries or when the home or config folder
    /// is unknown.
    pub(crate) fn resolve(
        &self,
        entry: &str,
        source: &str,
        reach: SessionAddedFolderReach,
    ) -> Option<PathBuf> {
        let path = Path::new(entry);
        // A `//` lead, a `..` step and a wildcard are read by rules the daemon does not hold.
        if entry.starts_with("//")
            || entry.contains(['*', '?', '['])
            || path.components().any(|step| step == Component::ParentDir)
        {
            return None;
        }
        if self.rules.is_absolute(entry) {
            return Some(path.to_path_buf());
        }
        if let Some(in_home) = entry.strip_prefix("~/") {
            if self.rules.is_absolute(in_home) {
                return None;
            }
            return self
                .home
                .as_ref()
                .map(|home| self.rules.join(&home.to_string_lossy(), in_home).into());
        }
        // A bare `~`, or another user's home.
        if entry.starts_with('~') {
            return None;
        }
        let is_user_sandbox_entry =
            reach == SessionAddedFolderReach::CommandsOnly && source == USER_SETTINGS_SOURCE;
        if is_user_sandbox_entry {
            let in_config = entry.strip_prefix("./").unwrap_or(entry);
            if self.rules.is_absolute(in_config) {
                return None;
            }
            return self
                .config_folder
                .as_ref()
                .map(|folder| self.rules.join(&folder.to_string_lossy(), in_config).into());
        }
        None
    }

    // Whether `place` lies in one of the working folders, compared by components.
    fn is_in_working_folder(&self, place: &Path) -> bool {
        self.working_folders
            .iter()
            .any(|folder| place.starts_with(folder))
    }
}

impl ClaudeAddedFolderReports {
    /// Reports through `dispatch`, which writes each list on its session's record.
    pub(crate) fn new(dispatch: Arc<dyn InboundDispatch>) -> Self {
        Self {
            dispatch,
            shown: Mutex::default(),
        }
    }

    /// Writes `added_folders` on the session's record, each as written, where they differ from
    /// what the daemon last wrote there for the session's process, and warns of each it could not
    /// place then, so an unchanged reading warns once; a write the record refused is tried again,
    /// and warned of again, at the next reading.
    pub(crate) async fn report(&self, session_id: SessionId, added_folders: &[ClaudeAddedFolder]) {
        let mut shown = self.shown.lock().await;
        let listed: Vec<SessionAddedFolder> = added_folders
            .iter()
            .map(|added| added.folder.clone())
            .collect();
        if shown.get(&session_id) == Some(&listed) {
            return;
        }
        for unplaced in added_folders.iter().filter(|added| added.place.is_none()) {
            tracing::warn!(
                %session_id,
                source = unplaced.source,
                entry = unplaced.folder.path.as_str(),
                "a folder the person's Claude Code settings add could not be placed, so it is \
                 shown as written and granted nothing"
            );
        }
        let row = SessionScopedRow::AddedFoldersChanged(SessionAddedFoldersChangedPayload {
            session_id,
            added_folders: listed.clone(),
        });
        let written = dispatch_delivery(
            &*self.dispatch,
            claude_delivery_origin(None, None),
            InboundDelivery::SessionEvent { row },
        )
        .await;
        if written.is_some() {
            shown.insert(session_id, listed);
        }
    }

    /// Forgets what the session's record shows once its process ended, so the next process's first
    /// reading is written whatever it holds.
    pub(crate) async fn forget_process(&self, session_id: SessionId) {
        self.shown.lock().await.remove(&session_id);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sidekicks_contracts::session::controls::methods::PermissionLevel;
    use sidekicks_platforms::PathRules;
    use sidekicks_provider::background_work::BackgroundWorkForms;

    use super::*;
    use crate::DESCRIPTOR;
    use crate::spawn::settings::{ClaudePermissionsRequest, compose_claude_permissions};

    fn reply(sources: &Value) -> ClaudeSettingsReply {
        let raw = serde_json::value::to_raw_value(&json!({ "sources": sources }))
            .expect("the reply serializes");
        ClaudeSettingsReply::read(Some(&raw))
    }

    #[test]
    fn only_the_persons_and_the_administrators_folders_get_the_file_tools_at_sandboxed() {
        let working_folders = [PathBuf::from("/work/tree")];
        let places = ClaudeAddedFolderPlaces {
            rules: PathRules::Posix,
            working_folders: &working_folders,
            home: Some(PathBuf::from("/home/me")),
            config_folder: Some(PathBuf::from("/home/me/.claude")),
        };
        let sources = json!([
            {"source": "userSettings", "settings": {
                "permissions": {"additionalDirectories": [
                    "/home/me/docs", "~/notes", "../relative", "/work/tree/sub", "", "~",
                ]},
                "sandbox": {"filesystem": {"allowWrite": [
                    "/home/me/cache", "/shared/org", "./build", "~/build/**",
                ]}},
            }},
            {"source": "projectSettings", "settings": {
                "permissions": {"additionalDirectories": ["/repository/chosen"]},
            }},
            {"source": "localSettings", "settings": {
                "permissions": {"additionalDirectories": ["/repository/local"]},
            }},
            {"source": "policySettings", "settings": {
                "permissions": {"additionalDirectories": ["/shared/org", "/home/me/docs/"]},
            }},
        ]);

        let added_folders =
            read_claude_added_folders(&reply(&sources), &places).expect("the sources read");

        let folder = |path: &str, reach| SessionAddedFolder {
            path: FilesystemPath::new(path.to_owned()).expect("a path"),
            reach,
        };
        let shown: Vec<SessionAddedFolder> = added_folders
            .iter()
            .map(|added| added.folder.clone())
            .collect();
        // An entry the daemon cannot place is shown as written, and granted nothing below.
        assert_eq!(
            shown,
            [
                folder("/home/me/docs", SessionAddedFolderReach::FilesAndCommands),
                folder("~/notes", SessionAddedFolderReach::FilesAndCommands),
                folder("../relative", SessionAddedFolderReach::FilesAndCommands),
                folder("~", SessionAddedFolderReach::FilesAndCommands),
                folder("/home/me/cache", SessionAddedFolderReach::CommandsOnly),
                folder("/shared/org", SessionAddedFolderReach::FilesAndCommands),
                folder("./build", SessionAddedFolderReach::CommandsOnly),
                folder("~/build/**", SessionAddedFolderReach::CommandsOnly),
            ]
        );
        let document = compose_claude_permissions(
            &ClaudePermissionsRequest {
                credential_deny_paths: &[],
                memory_folders: &[],
                working_folders: &working_folders,
                session_rules: &[],
                path_rules: PathRules::Posix,
                background_work: &BackgroundWorkForms::of_providers(&[&DESCRIPTOR]),
                added_folders: &added_folders,
            },
            &[],
            Some(PermissionLevel::Sandboxed),
        )
        .expect("the rules compose");
        let edits: Vec<&str> = document
            .allow
            .iter()
            .map(String::as_str)
            .filter(|rule| rule.starts_with("Edit("))
            .collect();
        assert_eq!(
            edits,
            [
                "Edit(//work/tree/**)",
                "Edit(//home/me/docs/**)",
                "Edit(~/notes/**)",
                "Edit(//shared/org/**)",
            ]
        );

        let misshapen = json!([{"source": "userSettings", "settings": {
            "permissions": {"additionalDirectories": "/home/me/docs"},
        }}]);
        assert!(read_claude_added_folders(&reply(&misshapen), &places).is_err());
        assert!(read_claude_added_folders(&ClaudeSettingsReply::read(None), &places).is_err());
    }
}
