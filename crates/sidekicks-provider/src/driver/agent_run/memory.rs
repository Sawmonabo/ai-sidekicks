//! Load the authorized head for a new launch. Running conversations keep their own snapshot.

use std::borrow::Cow;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::account::memory_import::note_directory;
use crate::switch_variable::is_switched_on;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::{AgentMemoryScope, ToolName};
use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::{DistributionPath, PathRules};
use sidekicks_store::data_folder::agent_memory_folder;

/// The environment switch for agent notes shared across providers.
pub const DISABLE_AGENT_MEMORY: &str = "CLAUDE_CODE_DISABLE_AUTO_MEMORY";

/// The directory name used by both saved definitions and personal notes.
pub fn agent_memory_key(name: &str) -> String {
    name.replace(
        |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
        "-",
    )
}

/// An explicit session switch replaces the inherited variable. A provider's own answer
/// can still withhold notes under its managed settings.
pub fn agent_memory_enabled(switch: Option<bool>, environment: &[(String, String)]) -> bool {
    switch.unwrap_or_else(|| {
        !PathRules::NATIVE
            .environment_value(environment, DISABLE_AGENT_MEMORY)
            .is_some_and(is_switched_on)
    })
}

/// The notes index whose head is included in a new agent conversation.
pub const MEMORY_FILE: &str = "MEMORY.md";

const MEMORY_BYTES: u64 = 25 * 1024;
const MEMORY_LINES: usize = 200;
const EMPTY: &str =
    "Your MEMORY.md is currently empty. When you save new memories, they will appear here.";

/// The folder captured with an agent's definition and the instructions that expose it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMemory {
    name: ToolName,
    folder: PathBuf,
    scope: AgentMemoryScope,
    native: bool,
    // An index is private to a running conversation. A saved definition never includes it.
    #[serde(skip)]
    active: Option<ActiveNotes>,
}

#[derive(Clone, PartialEq, Eq)]
struct ActiveNotes {
    folder: PathBuf,
    index: Option<Arc<str>>,
}

impl std::fmt::Debug for AgentMemory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentMemory")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl AgentMemory {
    /// Captures the location without reading any note.
    pub fn new(name: ToolName, folder: PathBuf, scope: AgentMemoryScope, native: bool) -> Self {
        Self {
            name,
            folder,
            scope,
            native,
            active: None,
        }
    }

    /// The provider path to protect, including while notes are disabled. No index is read.
    pub fn declared_folder(&self, guest: Option<(&WslPlace, &Path)>) -> PathBuf {
        self.paths(guest).0
    }

    // The path seen by the provider and the path used by the daemon to read the index.
    fn paths(&self, guest: Option<(&WslPlace, &Path)>) -> (PathBuf, PathBuf) {
        match guest {
            Some((_, mounted)) if self.scope == AgentMemoryScope::User => {
                let name = self
                    .folder
                    .file_name()
                    .expect("The agent memory folder names its owner");
                let folder = agent_memory_folder(mounted).join(name);
                (
                    PathBuf::from(PathRules::NATIVE.posix_form(&folder)),
                    self.folder.clone(),
                )
            }
            Some((place, _)) => {
                let linux_path = PathRules::NATIVE.posix_form(&self.folder);
                let source = DistributionPath {
                    distro: place.distro.as_str().to_owned(),
                    linux_path: linux_path.clone(),
                }
                .windows_path();
                (PathBuf::from(linux_path), source)
            }
            None => (self.folder.clone(), self.folder.clone()),
        }
    }

    /// Reads at most one bounded head when enabled. A missing index starts empty.
    pub async fn enable(&mut self, guest: Option<(&WslPlace, &Path)>) -> io::Result<()> {
        let (folder, source) = self.paths(guest);
        let head = read_index(source, self.scope, self.native).await?;
        if self.native {
            self.active = Some(ActiveNotes {
                folder,
                index: None,
            });
            return Ok(());
        }
        let scope = self.scope;
        let name = &self.name;

        let scope = match scope {
            AgentMemoryScope::User => {
                "Since this memory is shared across all your projects, keep what you learn general."
            }
            AgentMemoryScope::Project => {
                "Since this memory is kept in the repository and shared through version control, tailor it to this project."
            }
            AgentMemoryScope::Local => {
                "Since this memory is kept with this working folder and not in the repository, tailor it to this project and this machine."
            }
        };
        let memory = format!(
            r"# Agent memory

You have a persistent, file-based memory at `{folder}`: your own notes as the {name} agent, kept across conversations. Use your file tools to read and write Markdown notes in this folder.

{scope}

Save what a later conversation will need and cannot read from the project: the person's preferences and corrections, decisions about the work that the code and its history do not show, and where to find things outside the project. Do not save what the code, git history or instruction files already say, or details of the task in hand. Never save secrets. If the person asks you to remember something, save it at once; if they ask you to forget something, remove it.

Keep each note in its own Markdown file in the folder, and add a one-line pointer to it in `MEMORY.md` (`- [Title](file.md) — one-line hook`). Only the first 200 lines or 25 KB of `MEMORY.md` are loaded when a conversation starts, so keep it short.

A note records what was true when it was written. Before relying on one for something that may have changed, check the current state. The head below is from when this conversation started; read the folder for anything newer.

## MEMORY.md

{head}",
            folder = folder.display(),
            name = name.as_str()
        );
        self.active = Some(ActiveNotes {
            folder,
            index: Some(memory.into()),
        });
        Ok(())
    }

    /// Removes both the grant and the index without forgetting where the notes belong.
    pub fn disable(&mut self) {
        self.active = None;
    }

    /// The folder to grant this agent while memory is on.
    pub fn active_folder(&self) -> Option<&Path> {
        self.active.as_ref().map(|active| active.folder.as_path())
    }

    /// The active All projects folder, in the provider's spelling.
    pub fn active_user_folder(&self) -> Option<&Path> {
        self.active_folder()
            .filter(|_| self.scope == AgentMemoryScope::User)
    }

    /// Only a provider handling memory itself should receive a native scope.
    pub fn native_scope(&self) -> Option<AgentMemoryScope> {
        self.active
            .as_ref()
            .is_some_and(|active| active.index.is_none())
            .then_some(self.scope)
    }

    /// Prepends the index only for a conversation allowed to use memory.
    pub fn with_instructions<'a>(&self, instructions: &'a str) -> Cow<'a, str> {
        match self
            .active
            .as_ref()
            .and_then(|active| active.index.as_ref())
        {
            Some(memory) => Cow::Owned(format!("{memory}\n\n{instructions}")),
            None => Cow::Borrowed(instructions),
        }
    }
}

async fn read_index(path: PathBuf, scope: AgentMemoryScope, native: bool) -> io::Result<String> {
    let bytes = tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
        // User folders are <data>/agent-memory/<key>. Project and local folders
        // have one extra .claude component below the prepared checkout.
        let depth = if scope == AgentMemoryScope::User {
            2
        } else {
            3
        };
        let root = path
            .ancestors()
            .nth(depth)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let mut bytes = Vec::new();
        if let Some(held) = note_directory(root, &path, scope == AgentMemoryScope::User)?
            && let Some((file, _)) = held.open_isolated_file(&path, Path::new(MEMORY_FILE))?
            && !native
        {
            file.take(MEMORY_BYTES).read_to_end(&mut bytes)?;
            held.require_named_entry(&path)?;
        }
        Ok(bytes)
    })
    .await
    .map_err(io::Error::other)??;
    let text = String::from_utf8_lossy(&bytes);
    if text.is_empty() {
        return Ok(EMPTY.to_owned());
    }
    Ok(text.split_inclusive('\n').take(MEMORY_LINES).collect())
}
