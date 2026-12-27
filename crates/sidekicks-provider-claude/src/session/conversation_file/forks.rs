//! A person's message traced through the forks of a Claude Code conversation, and the point a fork
//! keeps a conversation up to so it ends before one of its entries.

use std::collections::HashSet;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;

use sidekicks_contracts::turn::ProviderTurnId;

use super::{check_session_id, find_conversation_file_in, list_project_folders, read_entries};

/// Where a fork of a conversation ends so it stops before one of its entries.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClaudeForkPoint {
    /// The entry is the conversation's first, so the fork keeps none of it.
    AtStart,
    /// The fork keeps the conversation up to the entry with this uuid.
    After(String),
    /// The conversation's file holds no such entry.
    EntryMissing,
}

/// The entry of a conversation that holds a person's message, as [`resolve_claude_message`]
/// traces it.
pub(crate) struct ClaudeMessageEntry {
    /// The entry's uuid.
    pub(crate) uuid: String,
    /// Whether the cut can be retried under the id of a merged command or a fork's copy.
    pub(crate) needs_resend: bool,
}

/// The entry of conversation `conversation_id` that holds the person's message `message_id`: the
/// entry itself, or the copy each fork made of it, followed down the conversations each one forked
/// from. With an immutable `turn`, the queue's id identifies the physical
/// opening prompt on this exact binding. Returns `None` if the message is
/// missing or the chain is broken. Fails on a missing
/// conversation file, an invalid conversation id or any other read error.
pub(crate) async fn resolve_claude_message(
    config_folder: &Path,
    conversation_id: &str,
    message_id: &str,
    turn: Option<&ProviderTurnId>,
) -> io::Result<Option<ClaudeMessageEntry>> {
    check_session_id(conversation_id)?;
    let copied_opener = turn
        .filter(|id| id.as_str() != message_id)
        .map(|_| message_id);
    let message_id = turn.map_or(message_id, ProviderTurnId::as_str);
    // Listed once, so each fork walked past is looked up without listing the folders again.
    let project_folders = list_project_folders(config_folder).await?;
    // The conversations walked past, each a fork of the next, with their files.
    let mut forks = Vec::new();
    let mut visited = HashSet::new();
    let mut conversation = conversation_id.to_owned();
    let (mut found, is_mapped) = loop {
        let file = find_conversation_file_in(&project_folders, &conversation)
            .await?
            .ok_or(io::ErrorKind::NotFound)?;
        let mut hit = None;
        let mut physical = None;
        let mut source = None;
        // Matched by the id the message was sent with, which a prompt taken mid-turn keeps apart
        // from its entry's uuid.
        read_entries(&file, |entry| {
            // An ancestor can be gone. Prefer the recorded id if it still
            // resolves here, otherwise accept only this copy's exact opening.
            if forks.is_empty()
                && let Some(opener) = copied_opener
                && entry.uuid.as_deref() == Some(opener)
                && entry.is_person_prompt()
                && entry.forked_from.as_ref().is_some_and(|source| {
                    source
                        .session_id
                        .as_deref()
                        .is_some_and(|id| check_session_id(id).is_ok())
                        && source
                            .message_uuid
                            .as_deref()
                            .is_some_and(|id| !id.is_empty())
                })
            {
                physical = Some((opener.to_owned(), true));
            }
            let is_merged = entry.merged_message(message_id);
            // A direct copy still identifies its original prompt after its parent was purged.
            let copies_message = entry
                .forked_from
                .as_ref()
                .is_some_and(|source| source.message_uuid.as_deref() == Some(message_id));
            if (entry.message_id() == Some(message_id) || is_merged || copies_message)
                && let Some(uuid) = entry.uuid.filter(|uuid| !uuid.is_empty())
            {
                // A copy of a queued command can keep the original source_uuid, so its fork
                // is already known without walking the ancestor files.
                hit = Some((uuid, is_merged || entry.forked_from.is_some()));
                return ControlFlow::Break(());
            }
            if source.is_none() {
                source = entry
                    .forked_from
                    .and_then(|fork_source| fork_source.session_id);
            }
            ControlFlow::Continue(())
        })
        .await?;
        if let Some(uuid) = hit.or(physical) {
            break uuid;
        }
        visited.insert(conversation.clone());
        // A source read from a file is joined onto a folder only as one plain path component.
        let Some(source) =
            source.filter(|source| !visited.contains(source) && check_session_id(source).is_ok())
        else {
            return Ok(None);
        };
        forks.push((std::mem::replace(&mut conversation, source), file));
    };
    let needs_resend = !forks.is_empty() || is_mapped;
    for (fork, file) in forks.into_iter().rev() {
        let Some(copy) = find_fork_copy(&file, &conversation, &found).await? else {
            return Ok(None);
        };
        (conversation, found) = (fork, copy);
    }
    Ok(Some(ClaudeMessageEntry {
        uuid: found,
        needs_resend,
    }))
}

/// Whether the conversation `file` is a fork of another: its first entry that carries
/// `forkedFrom` or is a turn's `user` or `assistant` entry carries `forkedFrom`, since a fork
/// writes its copies first. Reads only up to that entry; fails as the file cannot be opened or
/// read.
pub(crate) async fn is_claude_fork(file: &Path) -> io::Result<bool> {
    let mut is_fork = false;
    read_entries(file, |entry| {
        is_fork = entry.forked_from.is_some();
        let is_turn_entry = matches!(entry.entry_type.as_deref(), Some("user" | "assistant"));
        if is_fork || is_turn_entry {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .await?;
    Ok(is_fork)
}

/// Finds the parent of `entry_id`, skipping progress rows. A missing entry is distinct from
/// a first message. Fails if the file cannot be opened or read.
pub(crate) async fn read_claude_fork_point(
    file: &Path,
    entry_id: &str,
) -> io::Result<ClaudeForkPoint> {
    let mut links = super::chain::ChainLinks::default();
    let mut found = false;
    super::read_conversation_lines::<super::ConversationEntry>(
        tokio::fs::File::open(file).await?,
        file,
        0,
        |line| {
            found |= line.entry.uuid.as_deref() == Some(entry_id);
            links.record(line.entry, line.text);
            ControlFlow::Continue(())
        },
    )
    .await?;
    if !found {
        return Ok(ClaudeForkPoint::EntryMissing);
    }
    let rows = links.through(Some(entry_id))?.rows;
    Ok(rows
        .into_iter()
        .rev()
        .skip(1)
        .find(|row| !row.progress)
        .map_or(ClaudeForkPoint::AtStart, |row| {
            ClaudeForkPoint::After(row.id)
        }))
}

// The uuid of the entry of the fork in `file` that copies entry `entry_uuid` of conversation
// `source`, `None` where the fork was cut before it.
async fn find_fork_copy(file: &Path, source: &str, entry_uuid: &str) -> io::Result<Option<String>> {
    let mut copy = None;
    read_entries(file, |entry| {
        let is_copy = entry.forked_from.as_ref().is_some_and(|fork_source| {
            fork_source.session_id.as_deref() == Some(source)
                && fork_source.message_uuid.as_deref() == Some(entry_uuid)
        });
        if is_copy && let Some(uuid) = entry.uuid {
            copy = Some(uuid);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .await?;
    Ok(copy)
}

#[cfg(test)]
mod tests;
