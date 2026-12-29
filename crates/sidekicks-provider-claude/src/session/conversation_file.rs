//! Claude Code's own record of one conversation, `<config folder>/projects/<project>/<id>.jsonl`:
//! one JSON entry per line, each with its own `uuid`. Read to find where a resume lands, which
//! message a fork keeps up to, which messages an ended process took, which command holds a
//! message merged into it and whether a cut Claude Code made took a message. On a purge the daemon
//! lists transcripts and their side files before removing anything. These are the
//! files Claude Code keeps for the conversation under the same config folder and the daemon's
//! scratch folder, a batch of conversations of one home listing each folder it searches once.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::lenient_json::{Lenient, LenientElement, LenientList, read_lenient};
use sidekicks_provider::wsl::GuestHome;
use sidekicks_provider::{lenient_object, skip_other_shapes};
use sidekicks_std::missing_entry::MissingEntry;

use crate::session::conversation_file::lines::read_conversation_lines;
use crate::session::frame_observation::ClaudeToolUseMetadata;
use crate::session::plan_files::find_claude_plan_files;
use crate::spawn::environment::{claude_config_folder, compose_claude_scratch_folder};

mod chain;
mod continuation;
pub(crate) mod copy;
pub(crate) use continuation::send_history;
pub(crate) mod cut_rows;
pub(crate) mod forks;
mod import;
mod transfer;
pub(crate) use import::{terminal_input, terminal_page};
pub(crate) mod lines;
pub(crate) mod peer_replies;
pub(crate) mod plans;
pub(crate) mod record;
pub(crate) mod title;

/// Find the exact opening of a wait without importing the conversation.
pub(crate) async fn terminal_wait_turn(
    folder: &Path,
    session: &str,
    position: &sidekicks_provider::driver::import::terminal::TurnPosition,
) -> io::Result<Option<String>> {
    let file = find_claude_conversation_file(folder, session)
        .await?
        .ok_or(io::ErrorKind::NotFound)?;
    Ok(chain::active_chain(&file, None)
        .await?
        .selected(position)
        .map(|(id, _)| id))
}

/// The turns of one conversation, in active parent order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClaudeConversationOutline {
    /// Index `n` is the uuid of the last entry of turn `n + 1`, so the length is the turn count.
    pub(crate) turn_end_uuids: Vec<String>,
    /// Index `n` is the uuid of the person's prompt that opens turn `n + 1`.
    pub(crate) prompt_uuids: Vec<String>,
}

/// Why a conversation's turns could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeConversationReadError {
    /// The distribution could not read the active conversation.
    #[error("the distribution could not read the conversation")]
    Distribution(#[source] DriverError),
    /// The home's project folders could not be searched for the conversation's file, or its
    /// length read.
    #[error("the conversation's file could not be found")]
    Search(#[source] io::Error),
}

/// Where Claude Code and the daemon keep the conversations' files of one Claude Code home.
pub(crate) struct ClaudeConversationFolders<'a> {
    /// The configuration folder of the Claude Code home the conversations ran on.
    pub(crate) config_folder: &'a Path,
    /// The providers' scratch folder, which holds the home's scratch folder.
    pub(crate) provider_scratch_folder: &'a Path,
}

/// A home's files of a batch of conversations in its project folders, as a purge lists them.
#[derive(Default)]
pub(crate) struct ClaudeConversationFiles {
    /// Each transcript, including empty ones, with its conversation's id.
    pub(crate) transcripts: Vec<(String, PathBuf)>,
    /// Each
    /// `<id>.jsonl.superseded-<when>` and each `<id>/` folder of helper transcripts and tool
    /// results.
    pub(crate) left_behind: Vec<PathBuf>,
}

// What an entry of a project folder is to one conversation.
enum ProjectEntry {
    // Its file, `<id>.jsonl`.
    Conversation,
    // Its folder `<id>/` or a copy Claude Code set aside, `<id>.orphaned-<when>-<suffix>.jsonl` or
    // `<id>.jsonl.superseded-<when>`.
    SetAside,
}

// The members of an entry the turn count, the taken read, the merged-command read, the fork reads
// and a reply wait's prompt check read, each read leniently: a member of another type reads as
// absent rather than dropping the line, and nothing else is kept.
#[derive(Deserialize)]
struct ConversationEntry {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    entry_type: Option<String>,
    #[serde(flatten)]
    links: chain::Links,
    #[serde(rename = "sessionId", default, deserialize_with = "read_lenient")]
    session_id: Option<String>,
    #[serde(rename = "isSidechain", default, deserialize_with = "read_lenient")]
    sidechain: Option<bool>,
    #[serde(rename = "isMeta", default, deserialize_with = "read_lenient")]
    is_meta: Option<bool>,
    #[serde(rename = "isSynthetic", default, deserialize_with = "read_lenient")]
    is_synthetic: Option<bool>,
    #[serde(default, alias = "parentToolUseId")]
    parent_tool_use_id: Option<de::IgnoredAny>,
    #[serde(rename = "turnOrigin", default, deserialize_with = "read_lenient")]
    turn_origin: Option<String>,
    #[serde(rename = "promptSource", default, deserialize_with = "read_lenient")]
    prompt_source: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    message: Option<ConversationMessage>,
    #[serde(default, deserialize_with = "read_lenient")]
    timestamp: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_meta: Option<LenientList<ClaudeToolUseMetadata>>,
    #[serde(rename = "parentUuid", default, deserialize_with = "read_lenient")]
    parent_uuid: Option<String>,
    #[serde(rename = "forkedFrom", default, deserialize_with = "read_lenient")]
    forked_from: Option<ConversationForkSource>,
    #[serde(default, deserialize_with = "read_lenient")]
    attachment: Option<ConversationAttachment>,
    #[serde(rename = "mergedSendUuids", default, deserialize_with = "read_lenient")]
    merged_send_uuids: Option<LenientList<String>>,
    #[serde(rename = "customTitle", default, deserialize_with = "read_lenient")]
    custom_title: Option<String>,
    #[serde(rename = "relocatedCwd", default, deserialize_with = "read_lenient")]
    relocated_cwd: Option<String>,
}

// The row a fork copied an entry from, in the conversation it forked.
#[derive(Deserialize)]
struct ConversationForkSource {
    #[serde(rename = "sessionId", default, deserialize_with = "read_lenient")]
    session_id: Option<String>,
    #[serde(rename = "messageUuid", default, deserialize_with = "read_lenient")]
    message_uuid: Option<String>,
}

// An attachment entry's kind and, for a prompt Claude Code took mid-turn, the id it was sent with.
#[derive(Deserialize)]
struct ConversationAttachment {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    attachment_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    source_uuid: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    prompt: Option<String>,
}

#[derive(Deserialize)]
struct ConversationMessage {
    #[serde(default, deserialize_with = "read_lenient")]
    role: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    content: Option<MessageContent>,
}

// A message's content as the outline reads it: text, or blocks and whether one is a tool's result.
enum MessageContent {
    Text,
    Blocks {
        has_tool_result: bool,
        has_prompt: bool,
        calls: Vec<String>,
        results: Vec<String>,
    },
}

// One content block of a message, as the outline reads its `type` and a reply wait a text
// block's text.
#[derive(Deserialize)]
struct ContentBlock {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_id: Option<String>,
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    block_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    text: Option<String>,
}

/// Finds the unique conversation file in this home, or `None` if absent. A resume can
/// cross project folders, so the current working folder does not identify the original file.
/// Fails on unreadable entries, ambiguous or non-file matches and invalid ids.
pub(crate) async fn find_claude_conversation_file(
    config_folder: &Path,
    provider_session_id: &str,
) -> io::Result<Option<PathBuf>> {
    check_session_id(provider_session_id)?;
    let project_folders = list_project_folders(config_folder).await?;
    find_conversation_file_in(&project_folders, provider_session_id).await
}

/// Evidence from one complete read in the home where a pull was launched.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum PullSnapshot {
    /// No file yet. Required before starting the command.
    Missing,
    /// A new file with incomplete lines, unresolved links or no turn yet.
    Writing,
    /// The complete file digest, including entries outside the active branch.
    Saved([u8; 32]),
}

/// A waiting prompt is a valid local conversation. A parseable prefix alone is not.
pub(crate) async fn pull_snapshot(folder: &Path, handle: &str) -> io::Result<PullSnapshot> {
    let Some(file) = find_claude_conversation_file(folder, handle).await? else {
        return Ok(PullSnapshot::Missing);
    };
    match chain::active_chain(&file, None).await {
        Ok(chain) if !chain.outline().prompt_uuids.is_empty() => {
            Ok(PullSnapshot::Saved(*chain.hash.as_bytes()))
        }
        Ok(_) => Ok(PullSnapshot::Writing),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(PullSnapshot::Writing),
        Err(error) => Err(error),
    }
}

/// Read only the active turns in the selected profile, on its original disk.
pub(crate) async fn read_claude_conversation_outline(
    spawner: &Spawner,
    spawn_environment: &[(String, String)],
    guest: Option<&GuestHome>,
    handle: &str,
) -> Result<Option<ClaudeConversationOutline>, ClaudeConversationReadError> {
    let rules = guest.map_or(PathRules::NATIVE, |_| PathRules::Posix);
    let Some(home) = claude_config_folder(spawn_environment, rules) else {
        return Ok(None);
    };
    if let Some(guest) = guest {
        return super::distribution::Request::Outline {
            home,
            handle: handle.to_owned(),
        }
        .send(spawner, guest)
        .await
        .map_err(ClaudeConversationReadError::Distribution);
    }
    read_local_outline(home, handle).await
}

pub(super) async fn read_local_outline(
    config_folder: PathBuf,
    handle: &str,
) -> Result<Option<ClaudeConversationOutline>, ClaudeConversationReadError> {
    let Some(file) = find_claude_conversation_file(&config_folder, handle)
        .await
        .map_err(ClaudeConversationReadError::Search)?
    else {
        return Ok(None);
    };
    let chain = chain::active_chain(&file, None)
        .await
        .map_err(ClaudeConversationReadError::Search)?;
    Ok(Some(chain.outline()))
}

/// Confirmed prompts, merged members and commands taken mid-turn.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct ClaudeReceipts {
    /// A recovery watch starts here, covering any append during the read itself.
    pub(crate) start_length: u64,
    /// Each peer prompt or merged member maps to the actual root of its turn.
    pub(crate) openings: HashMap<String, String>,
    /// Matching physical UUIDs only.
    pub(crate) taken: HashSet<String>,
    /// Every byte of an unchanged record was accounted for.
    pub(crate) complete: bool,
}

// A malformed UUID or merged list cannot be silently dropped when the
// absence of a single member could authorize sending the message again.
#[derive(Deserialize)]
struct ReceiptEntry {
    #[serde(rename = "isSidechain")]
    sidechain: Option<bool>,
    #[serde(rename = "type")]
    kind: String,
    uuid: Option<String>,
    #[serde(rename = "mergedSendUuids")]
    merged: Option<Vec<String>>,
    attachment: Option<ConversationAttachment>,
}

/// An as-yet missing transcript provides no proof. Watch from its first byte.
pub(crate) async fn terminal_receipt(
    folder: &Path,
    session: &str,
    message: String,
) -> io::Result<ClaudeReceipts> {
    let Some(file) = find_claude_conversation_file(folder, session).await? else {
        return Ok(ClaudeReceipts::default());
    };
    find_claude_taken_messages(&file, &[message]).await
}

/// Fail if the record cannot be opened or read. A partial record can still
/// confirm an exact match. Only a finished process can establish absence.
pub(crate) async fn find_claude_taken_messages(
    file: &Path,
    message_uuids: &[String],
) -> io::Result<ClaudeReceipts> {
    let mut receipts = ClaudeReceipts::default();
    if message_uuids.is_empty() {
        return Ok(receipts);
    }
    let mut unfound: HashSet<&str> = message_uuids.iter().map(String::as_str).collect();
    let opened = tokio::fs::File::open(file).await?;
    let before = opened.metadata().await?;
    receipts.start_length = before.len();
    let mut valid_bytes = 0_u64;
    let mut complete = true;
    let mut saw_input = false;
    let end = read_conversation_lines::<ReceiptEntry>(opened, file, 0, |line| {
        let entry = line.entry;
        complete &= line.is_terminated && !entry.kind.is_empty();
        valid_bytes += line.text.len() as u64 + 1;
        if entry.sidechain == Some(true) {
            return ControlFlow::Continue(());
        }
        let mut take = |id: &str, opening: Option<&str>| {
            if unfound.remove(id) {
                receipts.taken.insert(id.to_owned());
                if let Some(root) = opening.filter(|root| !root.is_empty()) {
                    receipts.openings.insert(id.to_owned(), root.to_owned());
                }
            }
        };
        let command = entry
            .attachment
            .as_ref()
            .and_then(ConversationAttachment::queued_command_id);
        if entry.kind == "user" {
            let root = entry.uuid.as_deref().filter(|_| command.is_none());
            if let Some(id) = command
                .or(entry.uuid.as_deref())
                .filter(|id| !id.is_empty())
            {
                take(id, root);
                saw_input = true;
            } else {
                complete = false;
            }
            if let Some(merged) = entry.merged {
                for member in merged {
                    complete &= !member.is_empty();
                    take(&member, root);
                }
            }
        } else if let Some(id) = command {
            take(id, None);
            saw_input = true;
        } else if entry.kind == "attachment" {
            let kind = entry
                .attachment
                .as_ref()
                .and_then(|item| item.attachment_type.as_deref());
            complete &= !matches!(kind, None | Some("" | "queued_command"));
        }
        if unfound.is_empty() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .await?;
    // The shared reader skips malformed and over-limit lines. They may hold
    // the missing receipt, as may an unterminated final line.
    if !unfound.is_empty()
        && complete
        && saw_input
        && valid_bytes == end
        && end == before.len()
        && let Ok(after) = tokio::fs::metadata(file).await
        && let (Ok(start), Ok(finish)) = (before.modified(), after.modified())
    {
        receipts.complete = end == after.len() && start == finish;
    }
    Ok(receipts)
}

/// Lists the project folders of `config_folder` for the files of each of `session_ids`. Fails with
/// `InvalidInput`, before anything is listed, for an id that is not one plain path component,
/// else with the first read failure.
pub(crate) async fn list_claude_conversation_files(
    config_folder: &Path,
    session_ids: &[&str],
) -> io::Result<ClaudeConversationFiles> {
    for session_id in session_ids {
        check_session_id(session_id)?;
    }
    let mut files = ClaudeConversationFiles::default();
    for project_folder in list_project_folders(config_folder).await? {
        let mut entries = tokio::fs::read_dir(&project_folder).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            for session_id in session_ids {
                match read_project_entry(name, session_id) {
                    Some(ProjectEntry::Conversation) => {
                        files
                            .transcripts
                            .push(((*session_id).to_owned(), entry.path()));
                    }
                    Some(ProjectEntry::SetAside) => {
                        files.left_behind.push(entry.path());
                    }
                    None => {}
                }
            }
        }
    }
    Ok(files)
}

/// Removes, for each of `session_ids`, which [`list_claude_conversation_files`] checked, what
/// Claude Code keeps beside its conversation file. Under the config
/// folder its file history, session environment, task list, debug log, uploads, dev mods and
/// image cache; under the home's scratch folder, the daemon's `CLAUDE_CODE_TMPDIR`, its folder in
/// each project, and the proven plans in each specific directory. Each scratch and plans
/// folder is listed once. Fails with the first read or removal failure.
pub(crate) async fn delete_claude_side_files(
    folders: &ClaudeConversationFolders<'_>,
    session_ids: &[&str],
    plans: &BTreeMap<PathBuf, BTreeSet<String>>,
) -> io::Result<()> {
    let config_folder = folders.config_folder;
    let scratch_projects = list_scratch_projects(&compose_claude_scratch_folder(
        folders.provider_scratch_folder,
        config_folder,
    ))
    .await?;
    let mut removed = Vec::new();
    for session_id in session_ids {
        removed.extend([
            config_folder.join("file-history").join(session_id),
            config_folder.join("session-env").join(session_id),
            config_folder.join("tasks").join(session_id),
            config_folder
                .join("debug")
                .join(format!("{session_id}.txt")),
            config_folder.join("uploads").join(session_id),
            config_folder.join("dev-mods").join(session_id),
            config_folder.join("image-cache").join(session_id),
        ]);
        removed.extend(
            scratch_projects
                .iter()
                .map(|scratch_project| scratch_project.join(session_id)),
        );
    }
    for path in removed {
        let root = if path.starts_with(config_folder) {
            config_folder
        } else {
            folders.provider_scratch_folder
        };
        super::purge::remove_side_file(root, path, true).await?;
    }
    for path in find_claude_plan_files(plans).await? {
        let root = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let root = if root.starts_with(config_folder) {
            config_folder
        } else {
            root
        };
        super::purge::remove_side_file(root, path.clone(), false).await?;
    }
    Ok(())
}

// The caller checked that the id is a single path component. Forks reuse this same
// listing for every ancestor, which can belong to a different project.
async fn find_conversation_file_in(
    project_folders: &[PathBuf],
    provider_session_id: &str,
) -> io::Result<Option<PathBuf>> {
    let file_name = format!("{provider_session_id}.jsonl");
    let mut found = None;
    for project_folder in project_folders {
        let file = project_folder.join(&file_name);
        let Some(metadata) = tokio::fs::symlink_metadata(&file).await.none_if_missing()? else {
            continue;
        };
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The Claude Code conversation is not a regular file.",
            ));
        }
        if found.replace(file).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "More than one Claude Code project holds this conversation.",
            ));
        }
    }
    Ok(found)
}

// The folders of `<config folder>/projects/`, none where it is missing.
async fn list_project_folders(config_folder: &Path) -> io::Result<Vec<PathBuf>> {
    let Some(mut entries) = tokio::fs::read_dir(config_folder.join("projects"))
        .await
        .none_if_missing()?
    else {
        return Ok(Vec::new());
    };
    let mut folders = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        // A file among the project folders has no conversations, and asking inside it would fail.
        if entry.file_type().await?.is_dir() {
            folders.push(entry.path());
        }
    }
    Ok(folders)
}

/// The file of conversation `handle` in the Claude Code home `spawn_environment` names; `None`
/// where the home names no folder or holds no such file. Fails as the home cannot be listed.
pub(crate) async fn conversation_file_of(
    spawn_environment: &[(String, String)],
    guest: Option<&GuestHome>,
    handle: &str,
) -> io::Result<Option<PathBuf>> {
    let Some(config_folder) =
        super::conversation_home::host_config_folder(spawn_environment, guest)
    else {
        return Ok(None);
    };
    find_claude_conversation_file(&config_folder, handle).await
}

/// The conversation just before its process resumes it.
pub(crate) struct ClaudeResumeState {
    /// Whether the file holds a turn that the process can inherit.
    pub(crate) has_turns: bool,
    /// A retained handle for evidence appended by this resume, if available.
    pub(crate) checkpoint: Option<ClaudePromptCheckpoint>,
    /// The last name Claude Code wrote, which it can repeat before or after init.
    pub(crate) title: Option<String>,
    /// A fork with no turns of its own yet.
    pub(crate) is_copy: bool,
}

/// Reads the conversation's title and whether it has turns. Fails if the file cannot be read.
pub(crate) async fn read_resume_state(
    spawn_environment: &[(String, String)],
    guest: Option<&GuestHome>,
    handle: &str,
) -> io::Result<ClaudeResumeState> {
    let mut state = ClaudeResumeState {
        has_turns: false,
        checkpoint: None,
        title: None,
        is_copy: false,
    };
    let Some(file) = conversation_file_of(spawn_environment, guest, handle).await? else {
        return Ok(state);
    };
    let mut links = chain::ChainLinks::default();
    let opened = tokio::fs::File::open(&file).await?;
    let checkpoint = opened.try_clone().await.ok();
    let end = read_conversation_lines::<ConversationEntry>(opened, &file, 0, |line| {
        let mut entry = line.entry;
        if let Some(title) = entry.take_title() {
            state.title = Some(title);
        }
        links.record(entry, line.text);
        ControlFlow::Continue(())
    })
    .await?;
    // Never join a partial old line to a new write as proof of this launch.
    if let Some(input) = checkpoint
        && input
            .metadata()
            .await
            .is_ok_and(|metadata| metadata.len() == end)
    {
        state.checkpoint = Some(ClaudePromptCheckpoint { input, file, end });
    }
    let chain = links.active()?;
    state.has_turns = !chain.outline().prompt_uuids.is_empty();
    state.is_copy = chain.is_copy();
    Ok(state)
}

/// The exact conversation and end of its complete lines before a resume.
pub(crate) struct ClaudePromptCheckpoint {
    input: tokio::fs::File,
    file: PathBuf,
    end: u64,
}

impl ClaudePromptCheckpoint {
    /// Only new, complete user metadata in the originally opened file can prove the prompt.
    pub(crate) async fn contains(&mut self, prompt: &str) -> io::Result<bool> {
        let mut seen = false;
        let input = self.input.try_clone().await?;
        self.end =
            read_conversation_lines::<ConversationEntry>(input, &self.file, self.end, |line| {
                if line.is_terminated
                    && line.entry.entry_type.as_deref() == Some("user")
                    && line.entry.is_meta == Some(true)
                    && let Ok(frame) = serde_json::from_str::<
                        crate::delivery::messages::ClaudeMessageFrame,
                    >(line.text)
                    && frame.is_resume_prompt(prompt)
                {
                    seen = true;
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            })
            .await?;
        Ok(seen)
    }
}

// Refuses an id that is not one plain path component, `[A-Za-z0-9_-]+`, since the purge joins it
// onto folders it deletes: an empty id would name the folder itself and `..` its parent.
fn check_session_id(provider_session_id: &str) -> io::Result<()> {
    let is_plain = !provider_session_id.is_empty()
        && provider_session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if is_plain {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a Claude Code session id is not one plain path component",
        ))
    }
}

#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "Claude Code writes these names itself, in this spelling"
)]
fn read_project_entry(name: &str, session_id: &str) -> Option<ProjectEntry> {
    let rest = name.strip_prefix(session_id)?;
    if rest == ".jsonl" {
        return Some(ProjectEntry::Conversation);
    }
    let is_set_aside = rest.is_empty()
        || rest
            .strip_prefix(".orphaned-")
            .is_some_and(|rest| rest.ends_with(".jsonl"))
        || rest.starts_with(".jsonl.superseded-");
    is_set_aside.then_some(ProjectEntry::SetAside)
}

// The project folders of each folder Claude Code keeps under the scratch folder, `claude-<uid>/` or
// `claude/`, each holding a conversation's folder by its id: `<scratch>/<child>/<project>/`.
async fn list_scratch_projects(scratch_folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let Some(mut children) = tokio::fs::read_dir(scratch_folder)
        .await
        .none_if_missing()?
    else {
        return Ok(found);
    };
    while let Some(child) = children.next_entry().await? {
        if !child.file_type().await?.is_dir() {
            continue;
        }
        let mut projects = tokio::fs::read_dir(child.path()).await?;
        while let Some(project) = projects.next_entry().await? {
            if project.file_type().await?.is_dir() {
                found.push(project.path());
            }
        }
    }
    Ok(found)
}

// Hands each line of `file` that is a JSON object to `visit` until it breaks; fails as the file
// cannot be opened or read.
async fn read_entries(
    file: &Path,
    mut visit: impl FnMut(ConversationEntry) -> ControlFlow<()>,
) -> io::Result<()> {
    let opened = tokio::fs::File::open(file).await?;
    read_conversation_lines(opened, file, 0, |line| visit(line.entry)).await?;
    Ok(())
}

impl ConversationAttachment {
    fn queued_command_id(&self) -> Option<&str> {
        self.source_uuid.as_deref().filter(|uuid| {
            !uuid.is_empty() && self.attachment_type.as_deref() == Some("queued_command")
        })
    }
}

impl ConversationEntry {
    // Older messages may omit the session id. A different explicit owner invalidates the read.
    fn belongs_to_another_session(&self, native: &str) -> bool {
        matches!(self.entry_type.as_deref(), Some("user" | "assistant"))
            && self.session_id.as_deref().is_some_and(|id| id != native)
    }

    fn timestamp(&self) -> Option<Timestamp> {
        self.timestamp.as_deref()?.parse().ok()
    }

    fn is_system_prompt(&self) -> bool {
        self.entry_type.as_deref() == Some("user")
            && (self.turn_origin.as_deref() == Some("peer")
                || self.prompt_source.as_deref() == Some("system"))
    }

    // A person's prompt: a user entry that is no tool result and no entry Claude Code wrote itself.
    fn is_person_prompt(&self) -> bool {
        self.entry_type.as_deref() == Some("user")
            && self.links.is_compact_summary != Some(true)
            && self.is_meta != Some(true)
            && !self.is_system_prompt()
            && self
                .message
                .as_ref()
                .is_some_and(|message| match &message.content {
                    Some(MessageContent::Text) => true,
                    Some(MessageContent::Blocks {
                        has_tool_result, ..
                    }) => !has_tool_result,
                    None => false,
                })
    }

    // The earlier members of a command share its last member's entry.
    fn merged_message(&self, message_id: &str) -> bool {
        self.entry_type.as_deref() == Some("user")
            && self
                .merged_send_uuids
                .as_ref()
                .is_some_and(|LenientList(members)| members.iter().any(|uuid| uuid == message_id))
    }

    // A prompt taken mid-turn has its own attachment entry under another uuid.
    fn queued_command_id(&self) -> Option<&str> {
        self.attachment
            .as_ref()
            .and_then(ConversationAttachment::queued_command_id)
    }

    // The id the person's message was sent with, including a queued prompt.
    fn message_id(&self) -> Option<&str> {
        self.queued_command_id().or(self.uuid.as_deref())
    }
}

// Reads a `MessageContent` from a JSON string or array and skips any other shape.
struct MessageContentVisitor;

impl<'de> Visitor<'de> for MessageContentVisitor {
    type Value = Option<MessageContent>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_str<E: de::Error>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(Some(MessageContent::Text))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut blocks: A) -> Result<Self::Value, A::Error> {
        let mut has_tool_result = false;
        let mut has_prompt = false;
        let mut calls = Vec::new();
        let mut results = Vec::new();
        while let Some(block) = blocks.next_element::<LenientElement<ContentBlock>>()? {
            let Some(block) = block.0 else { continue };
            match block.block_type.as_deref() {
                Some("tool_result") => {
                    has_tool_result = true;
                    results.extend(block.tool_use_id);
                }
                Some("tool_use") => calls.extend(block.id),
                Some("text") if block.text.is_some() => has_prompt = true,
                Some("image") => has_prompt = true,
                _ => {}
            }
        }
        Ok(Some(MessageContent::Blocks {
            has_tool_result,
            has_prompt,
            calls,
            results,
        }))
    }

    skip_other_shapes!(
        visit_bool(bool),
        visit_i64(i64),
        visit_u64(u64),
        visit_f64(f64),
        visit_unit()
    );
    skip_other_shapes!(@map);
}

impl Lenient for MessageContent {
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Self>, D::Error> {
        deserializer.deserialize_any(MessageContentVisitor)
    }
}

lenient_object!(
    ReceiptEntry,
    ConversationEntry,
    ConversationMessage,
    ContentBlock,
    ConversationForkSource,
    ConversationAttachment
);

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::chain::ChainLinks;

    // Killed by opening a turn at a tool's result, which would count three turns, and by ending a
    // turn at any message but its last: `r2a` and `r2b`, two blocks of one reply around a tool's
    // result, stay two messages by uuid and the turn ends at `r2b`.
    #[test]
    fn the_outline_opens_a_turn_at_each_prompt_and_ends_it_at_its_last_message() {
        let answer = json!([
            {"uuid": "p1", "type": "user", "hasToolResult": false, "isMeta": false, "isCompactSummary": false},
            {"uuid": "r1", "type": "assistant", "hasToolResult": false, "isMeta": false, "isCompactSummary": false},
            {"uuid": "p2", "type": "user", "hasToolResult": false, "isMeta": false, "isCompactSummary": false},
            {"uuid": "r2a", "type": "assistant", "hasToolResult": false, "isMeta": false, "isCompactSummary": false},
            {"uuid": "t2", "type": "user", "hasToolResult": true, "isMeta": false, "isCompactSummary": false},
            {"uuid": "r2b", "type": "assistant", "hasToolResult": false, "isMeta": false, "isCompactSummary": false},
        ]);
        let mut links = ChainLinks::default();
        let mut previous = None;
        for mut row in answer.as_array().expect("messages").clone() {
            row["parentUuid"] = json!(previous);
            previous = Some(row["uuid"].clone());
            row["message"] = if row["hasToolResult"] == true {
                json!({"content":[{"type":"tool_result"}]})
            } else {
                json!({"content":[]})
            };
            let text = row.to_string();
            links.record(
                serde_json::from_value(row).expect("the message reads"),
                &text,
            );
        }
        let outline = links.active().expect("the chain reads").outline();

        assert_eq!(outline.prompt_uuids, ["p1", "p2"]);
        assert_eq!(outline.turn_end_uuids, ["r1", "r2b"]);
    }
}
