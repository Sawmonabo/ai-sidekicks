//! Claude Code's own record of one conversation, `<config folder>/projects/<project>/<id>.jsonl`:
//! one JSON entry per line, each with its own `uuid`. Read to find where a resume lands, which
//! message a fork keeps up to, which messages an ended process took, which command holds a
//! message merged into it and whether a cut Claude Code made took a message. On a purge its copies
//! are listed for Claude Code's own delete, and the daemon removes what that delete leaves: the
//! files Claude Code keeps for the conversation under the same config folder and the daemon's
//! scratch folder, a batch of conversations of one home listing each folder it searches once.

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::PathRules;
use sidekicks_provider::lenient_json::{Lenient, LenientElement, LenientList, read_lenient};
use sidekicks_provider::{lenient_object, skip_other_shapes};
use sidekicks_std::missing_entry::MissingEntry;

use crate::session::conversation_file::lines::read_conversation_lines;
use crate::session::conversation_file::plans::ClaudeConversationPlans;
use crate::session::plan_files::find_claude_plan_files;
use crate::spawn::environment::{claude_config_folder, compose_claude_scratch_folder};

pub(crate) mod cut_rows;
pub(crate) mod forks;
pub(crate) mod lines;
pub(crate) mod peer_replies;
pub(crate) mod plans;

/// The turns one conversation file holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeConversationOutline {
    /// Index `n` is the uuid of the last entry of turn `n + 1`, so the length is the turn count.
    pub(crate) turn_end_uuids: Vec<String>,
    /// Index `n` is the uuid of the person's prompt that opens turn `n + 1`.
    pub(crate) prompt_uuids: Vec<String>,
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

// The members of an entry the outline, the taken read, the merged-command read and the fork reads
// read, each read leniently: a member of another type reads as absent rather than dropping the
// line, and nothing else is kept.
#[derive(Deserialize)]
struct ConversationEntry {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    entry_type: Option<String>,
    #[serde(rename = "isMeta", default, deserialize_with = "read_lenient")]
    is_meta: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    message: Option<ConversationMessage>,
    #[serde(rename = "parentUuid", default, deserialize_with = "read_lenient")]
    parent_uuid: Option<String>,
    #[serde(rename = "forkedFrom", default, deserialize_with = "read_lenient")]
    forked_from: Option<ConversationForkSource>,
    #[serde(default, deserialize_with = "read_lenient")]
    attachment: Option<ConversationAttachment>,
    #[serde(rename = "mergedSendUuids", default, deserialize_with = "read_lenient")]
    merged_send_uuids: Option<LenientList<String>>,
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

/// Finds the conversation's file under any project folder of `config_folder`, or `None`. Fails
/// with any read failure but a missing projects folder, and with `InvalidInput` for an id that is
/// not one plain path component.
pub(crate) async fn find_claude_conversation_file(
    config_folder: &Path,
    provider_session_id: &str,
) -> io::Result<Option<PathBuf>> {
    check_session_id(provider_session_id)?;
    let project_folders = list_project_folders(config_folder).await?;
    find_conversation_file_in(&project_folders, provider_session_id).await
}

/// Reads a conversation file's turns line by line; a line that is not a JSON object is skipped.
/// Holds one line at a time, in a buffer up to twice the longest line, as the buffer doubles.
pub(crate) async fn read_claude_conversation_outline(
    file: &Path,
) -> io::Result<ClaudeConversationOutline> {
    let mut outline = ClaudeConversationOutline::default();
    let mut last_uuid: Option<String> = None;
    let mut is_prompt_seen = false;
    read_entries(file, |entry| {
        if entry.is_person_prompt() {
            if is_prompt_seen && let Some(uuid) = &last_uuid {
                outline.turn_end_uuids.push(uuid.clone());
            }
            is_prompt_seen = true;
            outline
                .prompt_uuids
                .push(entry.uuid.clone().unwrap_or_default());
        }
        if let Some(uuid) = entry.uuid.filter(|uuid| !uuid.is_empty()) {
            last_uuid = Some(uuid);
        }
        ControlFlow::Continue(())
    })
    .await?;
    if is_prompt_seen && let Some(uuid) = last_uuid {
        outline.turn_end_uuids.push(uuid);
    }
    Ok(outline)
}

/// Which of `message_uuids` the conversation file holds on a `user` entry, in their given order:
/// the messages Claude Code took. Read only once the process that held them has ended, since a
/// live process keeps a message past its turn's end and takes it later; the caller retries a read
/// that fails. Opens nothing for an empty list, stops once every uuid is found, and fails with
/// the file's open or read failure.
pub(crate) async fn find_claude_taken_messages(
    file: &Path,
    message_uuids: &[String],
) -> io::Result<Vec<String>> {
    if message_uuids.is_empty() {
        return Ok(Vec::new());
    }
    let mut unfound: HashSet<&str> = message_uuids.iter().map(String::as_str).collect();
    let mut found = HashSet::new();
    read_entries(file, |entry| {
        if entry.entry_type.as_deref() == Some("user")
            && let Some(uuid) = entry.uuid
            && unfound.remove(uuid.as_str())
        {
            found.insert(uuid);
        }
        if unfound.is_empty() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .await?;
    Ok(message_uuids
        .iter()
        .filter(|uuid| found.contains(*uuid))
        .cloned()
        .collect())
}

/// The uuid of the command Claude Code merged the person's message `message_uuid` into with
/// others, the message not being its last: messages that waited together are taken as one `user`
/// entry under the last member's uuid, its `mergedSendUuids` naming the others in send order.
/// `None` where no entry lists the message; stops at the first that does, and fails with the
/// file's open or read failure.
pub(crate) async fn find_claude_command_holding(
    file: &Path,
    message_uuid: &str,
) -> io::Result<Option<String>> {
    let mut found = None;
    read_entries(file, |entry| {
        let holds = entry.entry_type.as_deref() == Some("user")
            && entry.merged_send_uuids.is_some_and(|LenientList(members)| {
                members.iter().any(|uuid| uuid == message_uuid)
            });
        match entry.uuid.filter(|uuid| holds && !uuid.is_empty()) {
            Some(uuid) => {
                found = Some(uuid);
                ControlFlow::Break(())
            }
            None => ControlFlow::Continue(()),
        }
    })
    .await?;
    Ok(found)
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

// The conversation's file in the first of `project_folders` holding it, or `None`; the id is one
// plain path component already checked. Fails as a file's presence cannot be read.
async fn find_conversation_file_in(
    project_folders: &[PathBuf],
    provider_session_id: &str,
) -> io::Result<Option<PathBuf>> {
    let file_name = format!("{provider_session_id}.jsonl");
    for project_folder in project_folders {
        let file = project_folder.join(&file_name);
        if tokio::fs::try_exists(&file).await? {
            return Ok(Some(file));
        }
    }
    Ok(None)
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
    handle: &str,
) -> io::Result<Option<PathBuf>> {
    let Some(config_folder) = claude_config_folder(spawn_environment, PathRules::NATIVE) else {
        return Ok(None);
    };
    find_claude_conversation_file(&config_folder, handle).await
}

/// How many turns conversation `handle` holds in the Claude Code home `spawn_environment` names;
/// one with no file yet holds none. Fails as its home cannot be listed or its file read.
pub(crate) async fn read_turn_count(
    spawn_environment: &[(String, String)],
    handle: &str,
) -> io::Result<SafeInt<0>> {
    let count = match conversation_file_of(spawn_environment, handle).await? {
        Some(file) => read_claude_conversation_outline(&file)
            .await?
            .turn_end_uuids
            .len(),
        None => 0,
    };
    Ok(u64::try_from(count)
        .ok()
        .and_then(SafeInt::new)
        .expect("a conversation's turn count is far below the wire's integer cap"))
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

impl ConversationEntry {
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

    // The id the person's message was sent with: a prompt taken mid-turn's non-empty
    // `source_uuid`, else the entry's own `uuid`, as Claude Code's rewind and the SDK's fork match.
    fn message_id(&self) -> Option<&str> {
        self.attachment
            .as_ref()
            .filter(|attachment| attachment.attachment_type.as_deref() == Some("queued_command"))
            .and_then(|attachment| attachment.source_uuid.as_deref())
            .filter(|source_uuid| !source_uuid.is_empty())
            .or(self.uuid.as_deref())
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
    ConversationEntry,
    ConversationMessage,
    ContentBlock,
    ConversationForkSource,
    ConversationAttachment
);
