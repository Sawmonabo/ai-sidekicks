//! Claude Code's own record of one conversation, `<config folder>/projects/<project>/<id>.jsonl`:
//! one JSON entry per line, each with its own `uuid`. Read to find where a resume lands, which
//! message a fork keeps up to, which messages an ended process took, which command holds a
//! message merged into it and whether a cut Claude Code made took a message. On a purge its copies
//! are listed for Claude Code's own delete, and the daemon removes what that delete leaves: the
//! files Claude Code keeps for the conversation under the same config folder and the daemon's
//! scratch folder, a batch of conversations of one home listing each folder it searches once.

use std::collections::{BTreeSet, HashMap, HashSet};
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

use crate::agent_sdk::call::{AgentSdkReadyError, ClaudeAgentSdkCalls};
use crate::agent_sdk::session_messages::{
    ClaudeSessionMessage, ClaudeSessionMessagesError, read_claude_session_messages,
};
use crate::session::conversation_file::lines::read_conversation_lines;
use crate::session::conversation_file::plans::ClaudeConversationPlans;
use crate::session::frame_observation::ClaudeToolUseMetadata;
use crate::session::plan_files::find_claude_plan_files;
use crate::spawn::environment::{claude_config_folder, compose_claude_scratch_folder};

mod continuation;
pub(crate) use continuation::send_history;
pub(crate) mod cut_rows;
pub(crate) mod forks;
mod import;
pub(crate) use import::terminal_page;
pub(crate) mod lines;
pub(crate) mod peer_replies;
pub(crate) mod plans;
pub(crate) mod record;
pub(crate) mod title;

/// The turns of one conversation, as the Agent SDK reads its messages.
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
    /// bun or the Agent SDK's file was not ready for the read.
    #[error("the Agent SDK was not ready to read the conversation")]
    Unready(#[source] AgentSdkReadyError),
    /// The Agent SDK's read answered no messages.
    #[error("the Agent SDK could not read the conversation")]
    Read(#[source] ClaudeSessionMessagesError),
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
    /// Each non-empty `<id>.jsonl`, with its conversation's id: the files Claude Code's own delete
    /// removes, one each time it is asked.
    pub(crate) transcripts: Vec<(String, PathBuf)>,
    /// What Claude Code's own delete leaves: an empty `<id>.jsonl`, each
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
    #[serde(rename = "sessionId", default, deserialize_with = "read_lenient")]
    session_id: Option<String>,
    #[serde(rename = "isSidechain", default, deserialize_with = "read_lenient")]
    sidechain: Option<bool>,
    #[serde(rename = "isMeta", default, deserialize_with = "read_lenient")]
    is_meta: Option<bool>,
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
    content: Option<MessageContent>,
}

// A message's content as the outline reads it: text, or blocks and whether one is a tool's result.
enum MessageContent {
    Text,
    Blocks { has_tool_result: bool },
}

// One content block of a message, as the outline reads its `type` and a reply wait a text
// block's text.
#[derive(Deserialize)]
struct ContentBlock {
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

/// Reads the turns of conversation `handle` in the Claude Code home `spawn_environment` names, as
/// the Agent SDK's own read of its messages answers them under `agent_sdk`'s bun; `None`, with no
/// SDK call, where the home names no config folder or holds no file of the conversation. Fails as
/// the project folders cannot be searched, the SDK is not ready or its read answers no messages.
pub(crate) async fn read_claude_conversation_outline(
    spawner: &Spawner,
    agent_sdk: &ClaudeAgentSdkCalls,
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
    read_local_outline(spawner, agent_sdk, spawn_environment, home, handle).await
}

/// Reads the chain on the same filesystem as the SDK and the conversation.
pub(super) async fn read_local_outline(
    spawner: &Spawner,
    agent_sdk: &ClaudeAgentSdkCalls,
    spawn_environment: &[(String, String)],
    config_folder: PathBuf,
    handle: &str,
) -> Result<Option<ClaudeConversationOutline>, ClaudeConversationReadError> {
    let Some(file) = find_claude_conversation_file(&config_folder, handle)
        .await
        .map_err(ClaudeConversationReadError::Search)?
    else {
        return Ok(None);
    };
    let file_bytes = tokio::fs::metadata(&file)
        .await
        .map_err(ClaudeConversationReadError::Search)?
        .len();
    let ready = agent_sdk
        .ready()
        .await
        .map_err(ClaudeConversationReadError::Unready)?;
    let messages = read_claude_session_messages(
        spawner,
        &ready,
        config_folder,
        spawn_environment.to_vec(),
        handle,
        file_bytes,
    )
    .await
    .map_err(ClaudeConversationReadError::Read)?;
    Ok(Some(outline_messages(&messages)))
}

// The turns of `messages`, oldest first: a person's prompt, a user message holding no tool's
// result, opens one, which the last message before the next prompt ends. A message Claude Code
// wrote itself and a compaction's summary are no part of a turn.
fn outline_messages(messages: &[ClaudeSessionMessage]) -> ClaudeConversationOutline {
    let mut outline = ClaudeConversationOutline::default();
    let mut last_uuid: Option<&str> = None;
    for message in messages {
        if message.is_meta || message.is_compact_summary {
            continue;
        }
        if message.message_type == "user" && !message.has_tool_result {
            if !outline.prompt_uuids.is_empty()
                && let Some(uuid) = last_uuid
            {
                outline.turn_end_uuids.push(uuid.to_owned());
            }
            outline.prompt_uuids.push(message.uuid.clone());
        }
        last_uuid = Some(message.uuid.as_str());
    }
    if !outline.prompt_uuids.is_empty()
        && let Some(uuid) = last_uuid
    {
        outline.turn_end_uuids.push(uuid.to_owned());
    }
    outline
}

/// Confirmed prompts, merged members and commands taken mid-turn.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct ClaudeReceipts {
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
                    // Claude Code's delete refuses an empty one as no conversation.
                    Some(ProjectEntry::Conversation) if entry.metadata().await?.len() > 0 => {
                        files
                            .transcripts
                            .push(((*session_id).to_owned(), entry.path()));
                    }
                    Some(ProjectEntry::Conversation | ProjectEntry::SetAside) => {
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
/// Claude Code keeps beside its conversation file and its own delete leaves: under the config
/// folder its file history, session environment, task list, debug log, uploads, dev mods and
/// image cache; under the home's scratch folder, the daemon's `CLAUDE_CODE_TMPDIR`, its folder in
/// each project; and the plan files `plans` names, in the default plans folder and the folder of
/// each plan path. Each scratch and plans folder is listed once. Fails with the first read or
/// removal failure.
pub(crate) async fn delete_claude_side_files(
    folders: &ClaudeConversationFolders<'_>,
    session_ids: &[&str],
    plans: &ClaudeConversationPlans,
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
    let plan_folders: BTreeSet<PathBuf> = std::iter::once(config_folder.join("plans"))
        .chain(
            plans
                .plan_file_paths
                .iter()
                .filter_map(|path| path.parent().map(Path::to_path_buf)),
        )
        .collect();
    removed.extend(find_claude_plan_files(&plan_folders, &plans.plan_slugs).await?);
    for path in removed {
        sidekicks_std::file::remove_tree_awaited(&path).await?;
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
    let mut is_uuid_seen = false;
    let mut is_prompt_seen = false;
    let opened = tokio::fs::File::open(&file).await?;
    let checkpoint = opened.try_clone().await.ok();
    let end = read_conversation_lines::<ConversationEntry>(opened, &file, 0, |line| {
        let mut entry = line.entry;
        if let Some(title) = entry.take_title() {
            state.title = Some(title);
        }
        if matches!(entry.entry_type.as_deref(), Some("user" | "assistant")) {
            state.is_copy = entry.forked_from.is_some();
        }
        is_prompt_seen |= entry.is_person_prompt();
        if entry.uuid.is_some_and(|uuid| !uuid.is_empty()) {
            is_uuid_seen = true;
        }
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
    state.has_turns = is_prompt_seen && is_uuid_seen;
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
    fn timestamp(&self) -> Option<Timestamp> {
        self.timestamp.as_deref()?.parse().ok()
    }

    // A person's prompt: a user entry that is no tool result and no entry Claude Code wrote itself.
    fn is_person_prompt(&self) -> bool {
        self.entry_type.as_deref() == Some("user")
            && self.is_meta != Some(true)
            && self
                .message
                .as_ref()
                .is_some_and(|message| match &message.content {
                    Some(MessageContent::Text) => true,
                    Some(MessageContent::Blocks { has_tool_result }) => !has_tool_result,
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

    // The id the person's message was sent with, as rewind and the SDK's fork match.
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
        while let Some(block) = blocks.next_element::<LenientElement<ContentBlock>>()? {
            has_tool_result |= block
                .0
                .is_some_and(|block| block.block_type.as_deref() == Some("tool_result"));
        }
        Ok(Some(MessageContent::Blocks { has_tool_result }))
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

    use super::outline_messages;
    use crate::agent_sdk::session_messages::ClaudeSessionMessage;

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
        let messages: Vec<ClaudeSessionMessage> =
            serde_json::from_value(answer).expect("the answer reads");

        let outline = outline_messages(&messages);

        assert_eq!(outline.prompt_uuids, ["p1", "p2"]);
        assert_eq!(outline.turn_end_uuids, ["r1", "r2b"]);
    }
}
