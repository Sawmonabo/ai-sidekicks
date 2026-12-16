//! An agent's notes are loaded once per conversation and again only when switched back on.

use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::agent::definition::{AgentMemoryScope, ToolName};
use tokio::io::AsyncReadExt as _;

/// The notes index whose head is included in a new agent conversation.
pub const MEMORY_FILE: &str = "MEMORY.md";

const MEMORY_BYTES: u64 = 25 * 1024;
const MEMORY_LINES: usize = 200;
const EMPTY: &str =
    "Your MEMORY.md is currently empty. When you save new memories, they will appear here.";

/// The folder captured with an agent's definition and the instructions that expose it.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentMemory {
    name: ToolName,
    folder: PathBuf,
    scope: AgentMemoryScope,
    prefix: Option<Arc<str>>,
}

impl AgentMemory {
    /// Captures the location without reading any note.
    pub fn new(name: ToolName, folder: PathBuf, scope: AgentMemoryScope) -> Self {
        Self {
            name,
            folder,
            scope,
            prefix: None,
        }
    }

    /// Reads at most one bounded head when enabled. A missing index starts empty.
    pub async fn enable(&mut self) -> io::Result<()> {
        if self.prefix.is_some() {
            return Ok(());
        }
        let path = self.folder.as_path();
        let scope = self.scope;
        let name = &self.name;
        let head = read_index(path).await?;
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

You have a persistent, file-based memory at `{folder}`: your own notes as the {name} agent, kept across conversations. Read and write it with your file tools; doing so never asks the person, at any permission level.

{scope}

Save what a later conversation will need and cannot read from the project: the person's preferences and corrections, decisions about the work that the code and its history do not show, and where to find things outside the project. Do not save what the code, git history or instruction files already say, or details of the task in hand. Never save secrets. If the person asks you to remember something, save it at once; if they ask you to forget something, remove it.

Keep each note in its own Markdown file in the folder, and add a one-line pointer to it in `MEMORY.md` (`- [Title](file.md) — one-line hook`). Only the first 200 lines or 25 KB of `MEMORY.md` are loaded when a conversation starts, so keep it short.

A note records what was true when it was written. Before relying on one for something that may have changed, check the current state. The head below is from when this conversation started; read the folder for anything newer.

## MEMORY.md

{head}",
            folder = path.display(),
            name = name.as_str()
        );
        self.prefix = Some(memory.into());
        Ok(())
    }

    /// Removes both the grant and the index without forgetting where the notes belong.
    pub fn disable(&mut self) {
        self.prefix = None;
    }

    pub(super) fn active_folder(&self) -> Option<&Path> {
        self.prefix.as_ref().map(|_| self.folder.as_path())
    }

    /// Prepends the index only for a conversation allowed to use memory.
    pub fn with_instructions<'a>(&self, instructions: &'a str) -> Cow<'a, str> {
        match self.prefix.as_deref() {
            None => Cow::Borrowed(instructions),
            Some(memory) => Cow::Owned(format!("{memory}\n\n{instructions}")),
        }
    }
}

async fn read_index(path: &Path) -> io::Result<String> {
    let mut bytes = Vec::new();
    match tokio::fs::File::open(path.join(MEMORY_FILE)).await {
        Ok(file) => {
            file.take(MEMORY_BYTES).read_to_end(&mut bytes).await?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let text = String::from_utf8_lossy(&bytes);
    if text.is_empty() {
        return Ok(EMPTY.to_owned());
    }
    Ok(text.split_inclusive('\n').take(MEMORY_LINES).collect())
}
