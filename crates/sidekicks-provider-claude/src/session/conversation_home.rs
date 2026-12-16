//! The home that holds a Claude Code conversation, kept in its binding's recovery data: Claude Code
//! writes a conversation into the configuration home its process runs on, and a switch moves only
//! the sign-in, so after one the conversation stays in a home that is not the account's own, and
//! every later start resumes it there.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sidekicks_platforms::PathRules;
use sidekicks_provider::wsl::GuestHome;

use crate::session::restart::ended_process::ClaudeEndedConversation;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::environment::claude_config_folder;

// The key of a binding's recovery data that names the home holding its conversation.
const CONVERSATION_HOME_KEY: &str = "conversationHome";

/// The configuration home `runtime_metadata` names for its conversation, an absolute path; `None`
/// where it names none, so the conversation lives in the home of the account the binding names.
pub(crate) fn read_claude_conversation_home(
    runtime_metadata: &Map<String, Value>,
) -> Option<PathBuf> {
    runtime_metadata
        .get(CONVERSATION_HOME_KEY)
        .and_then(Value::as_str)
        .filter(|path| {
            PathRules::NATIVE.names_complete_location(path) || PathRules::Posix.is_absolute(path)
        })
        .map(PathBuf::from)
}

/// Recovery data naming `home` as the configuration home that holds the conversation.
pub(crate) fn claude_conversation_home_metadata(home: &Path) -> Map<String, Value> {
    Map::from_iter([(
        CONVERSATION_HOME_KEY.to_owned(),
        Value::from(home.to_string_lossy().into_owned()),
    )])
}

/// The path the daemon opens. Process arguments and stored metadata keep the provider spelling.
pub(crate) fn host_config_folder(
    environment: &[(String, String)],
    guest: Option<&GuestHome>,
) -> Option<PathBuf> {
    match guest {
        Some(guest) => claude_config_folder(environment, PathRules::Posix)
            .map(|folder| guest.host_path(&folder)),
        None => claude_config_folder(environment, PathRules::NATIVE),
    }
}

impl ClaudeEndedConversation {
    /// The original process's home as seen by the daemon.
    pub(crate) fn host_config_folder(&self) -> Option<PathBuf> {
        host_config_folder(&self.spawn_environment, self.guest.as_deref())
    }
}

impl ClaudeSpawnBoundLegs {
    /// The spelling of files and environment names in this process.
    pub(crate) fn path_rules(&self) -> PathRules {
        self.guest
            .as_ref()
            .map_or(PathRules::NATIVE, |_| PathRules::Posix)
    }

    /// The process's configuration home as seen by the daemon.
    pub(crate) fn host_config_folder(&self) -> Option<PathBuf> {
        host_config_folder(&self.spawn_environment, self.guest.as_deref())
    }

    /// Recovery data naming the configuration home a process started with these legs writes its
    /// conversation into, which every later binding of the conversation keeps; empty where its
    /// environment names none.
    pub(crate) fn conversation_home_record(&self) -> Map<String, Value> {
        claude_config_folder(&self.spawn_environment, self.path_rules())
            .map_or_default(|home| claude_conversation_home_metadata(&home))
    }
}
