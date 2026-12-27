//! Take back a released conversation. Compare only its surviving branch and
//! map the missing turns through the same historical mapper as an import.

use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_platforms::wsl::WslStream;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::{ReturnRead, ReturnedConversation, ReturnedHistory};
use sidekicks_provider::driver::record_reading::{RecordAnchor, RecordComparison};
use sidekicks_provider::driver::session_messages::{WriterRead, conversation_reference};
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_std::file::run_on_blocking_thread;
use tokio::io::{AsyncRead, AsyncReadExt as _};

use super::chain::{ChainLinks, OrderedRead};
use super::import::append_entry;
use super::lines::read_stream;
use super::{ConversationEntry, find_claude_conversation_file};
use crate::DESCRIPTOR;
use crate::delivery::messages::ClaudeMessageFrame;
use crate::inbox::distribution::GuestTerminal;
use crate::inbox::guest::TerminalOperation;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::session::frame_observation::ClaudeStreamFrameRead;

struct Source<'a> {
    home: PathBuf,
    session: &'a str,
    guest: Option<GuestTerminal>,
}

fn damaged() -> DriverError {
    internal(io::Error::from(io::ErrorKind::InvalidData))
}

async fn open_record(
    folder: &Path,
    session: &str,
) -> io::Result<(PathBuf, tokio::fs::File, std::fs::Metadata)> {
    let file = find_claude_conversation_file(folder, session)
        .await?
        .ok_or(io::ErrorKind::NotFound)?;
    let input = tokio::fs::File::open(&file).await?;
    let before = input.metadata().await?;
    Ok((file, input, before))
}

async fn unchanged(file: &Path, before: &std::fs::Metadata) -> io::Result<()> {
    let after = tokio::fs::metadata(file).await?;
    if before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

/// Stream only the named record from the original running distribution.
/// The final acknowledgement follows a check of the source on its own disk.
pub(crate) async fn send_history(
    folder: &Path,
    session: &str,
    mut stream: WslStream,
) -> io::Result<()> {
    let (file, input, before) = open_record(folder, session).await?;
    let len = before.len();
    stream.reply(&len).await?;
    if tokio::io::copy(&mut input.take(len), &mut stream).await? != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    unchanged(&file, &before).await?;
    stream.reply(&()).await
}

impl Source<'_> {
    async fn scan(
        &self,
        visit: impl FnMut(ConversationEntry, &str) -> Result<(), DriverError>,
    ) -> Result<blake3::Hash, DriverError> {
        if let Some(guest) = &self.guest {
            let mut stream = guest
                .open(TerminalOperation::Return {
                    folder: self.home.clone(),
                    session: self.session.to_owned(),
                })
                .await
                .map_err(internal)?;
            let length = stream.read_reply::<u64>().await.map_err(internal)?;
            let digest = scan((&mut stream).take(length), &self.home, length, visit).await?;
            stream.read_reply::<()>().await.map_err(internal)?;
            return Ok(digest);
        }
        let (file, input, before) = open_record(&self.home, self.session)
            .await
            .map_err(internal)?;
        let digest = scan(input.take(before.len()), &file, before.len(), visit).await?;
        unchanged(&file, &before).await.map_err(internal)?;
        Ok(digest)
    }
}

async fn scan(
    input: impl AsyncRead + Unpin,
    path: &Path,
    length: u64,
    mut visit: impl FnMut(ConversationEntry, &str) -> Result<(), DriverError>,
) -> Result<blake3::Hash, DriverError> {
    let mut valid = 0;
    let mut failure = None;
    let mut digest = blake3::Hasher::new();
    let end = read_stream::<ConversationEntry>(input, path, 0, |line| {
        if !line.is_terminated || line.entry.entry_type.as_deref().is_none_or(str::is_empty) {
            return ControlFlow::Break(());
        }
        valid += line.text.len() as u64 + 1;
        digest.update(line.text.as_bytes()).update(b"\n");
        if let Err(error) = visit(line.entry, line.text) {
            failure = Some(error);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .await
    .map_err(internal)?;
    if let Some(error) = failure {
        return Err(error);
    }
    // A skipped malformed or oversized line, even before the tip, can hide a branch.
    if end != length || valid != length {
        return Err(damaged());
    }
    Ok(digest.finalize())
}

// The first pass retains only the matches and links. A match on a rewound
// branch cannot authorize an import or suppress turns on the surviving one.
fn matched(
    entry: &ConversationEntry,
    text: &str,
    comparison: &RecordComparison<'_>,
) -> Result<Option<usize>, DriverError> {
    if entry.is_person_prompt() || entry.queued_command_id().is_some() {
        return Ok(entry
            .merged_send_uuids
            .iter()
            .flat_map(|ids| &ids.0)
            .map(String::as_str)
            .chain(entry.message_id())
            .chain(
                entry
                    .forked_from
                    .as_ref()
                    .and_then(|fork| fork.message_uuid.as_deref()),
            )
            .filter_map(|id| {
                comparison.position(&RecordAnchor::TurnOpening(QueueItemId::new(id).ok()?))
            })
            .max());
    }
    if entry.entry_type.as_deref() != Some("assistant") {
        return Ok(None);
    }
    let frame: ClaudeMessageFrame = serde_json::from_str(text).map_err(internal)?;
    let position = frame
        .provider_message_id()
        .into_iter()
        .chain(frame.tool_uses().map(|(id, _, _)| id))
        .filter_map(|id| comparison.position(&RecordAnchor::Step(id.to_owned())))
        .max();
    Ok(position)
}

impl ReturnedHistory for ClaudeDriver {
    fn read_return<'a>(
        &'a self,
        request: ReturnRead<'a>,
    ) -> BoxFuture<'a, Result<ReturnedConversation, DriverError>> {
        Box::pin(async move {
            let session = request
                .binding
                .resume_handle
                .as_deref()
                .ok_or_else(damaged)?;
            let (home, mut guest, owner) = self
                .sources
                .saved_home(request.session_id, request.binding, WriterRead::Current)
                .await?;
            let held = owner
                .retain(&self.sources.data_folder, guest.as_mut())
                .await?;
            let reference = conversation_reference(
                &DESCRIPTOR.provider_id(),
                guest.as_ref().map(|guest| &guest.place),
                &home,
                session,
            );
            let source = Source {
                home,
                session,
                guest: guest.map(|home| GuestTerminal {
                    home,
                    spawner: self.sources.spawner.clone(),
                }),
            };
            let key = |id: &str| {
                let mut hash = blake3::Hasher::new();
                hash.update(reference.text().as_str().as_bytes())
                    .update(id.as_bytes());
                hash.finalize().to_hex().to_string()
            };
            let comparison = RecordComparison::new(request.anchors);
            let mut matches = Vec::new();
            let mut links = ChainLinks::default();
            let before = source
                .scan(|entry, text| {
                    if matches!(entry.entry_type.as_deref(), Some("user" | "assistant"))
                        && (entry.session_id.as_deref().is_some_and(|id| id != session)
                            || entry.uuid.as_deref().is_none_or(str::is_empty)
                            || entry
                                .message
                                .as_ref()
                                .is_none_or(|message| message.content.is_none()))
                    {
                        return Err(damaged());
                    }
                    if let Some(id) = entry.uuid.as_ref() {
                        let previous = request.previous.is_some_and(|saved| key(id) == saved);
                        let position = matched(&entry, text, &comparison)?;
                        if previous || position.is_some() {
                            matches.push((id.clone(), position, previous));
                        }
                    }
                    links.record(entry, text);
                    Ok(())
                })
                .await?;
            let active = links.active().map_err(internal)?;
            let last = &active.rows.last().ok_or_else(damaged)?.id;
            let tip = key(last);
            matches.retain(|(id, _, _)| active.position(id).is_some());
            matches.sort_by_key(|(id, _, _)| active.position(id));
            let through = matches
                .iter()
                .filter_map(|(_, index, _)| *index)
                .max()
                .map_or(0, |index| index + 1);
            let kept_previous =
                request.previous.is_none() || matches.iter().any(|(_, _, previous)| *previous);
            let mut boundary = matches.last().map(|(id, _, _)| id.as_str());
            let mut turns = Vec::new();
            let mut rows = None;
            let mut usage = HashMap::<String, UsageAxisCounts>::new();
            let mut prefix = HashSet::new();
            if boundary != Some(last.as_str()) {
                let mut ordered = OrderedRead::default();
                let after = source
                    .scan(|entry, text| {
                        let mut error = None;
                        ordered
                            .take(&active, entry, text, |entry, text| {
                                let id = entry.uuid.as_deref().ok_or(io::ErrorKind::InvalidData)?;
                                // A terminal can finish the desktop's last prompt without
                                // another user message. Keep everything after the matched entry.
                                let known = boundary.is_some();
                                if boundary == Some(id) {
                                    boundary = None;
                                }
                                if entry.forked_from.is_none()
                                    && entry.entry_type.as_deref() == Some("assistant")
                                    && let Some(reading) = ClaudeStreamFrameRead::read(text)
                                        .and_then(|frame| frame.message_usage())
                                {
                                    if known {
                                        prefix.insert(reading.message_id);
                                    } else if !prefix.contains(&reading.message_id) {
                                        let count = usage.entry(reading.message_id).or_default();
                                        *count = count.larger(reading.counts);
                                    }
                                }
                                if !known {
                                    error = append_entry(
                                        &entry,
                                        text,
                                        request.session_id,
                                        &mut turns,
                                        &mut rows,
                                    )
                                    .err();
                                }
                                Ok::<_, io::Error>(error.is_none())
                            })
                            .map_err(internal)?;
                        error.map_or(Ok(()), Err)
                    })
                    .await?;
                if before != after || !ordered.complete(&active) || boundary.is_some() {
                    return Err(damaged());
                }
            }
            if let Some(held) = held {
                run_on_blocking_thread(move || held.verify_entry())
                    .await
                    .map_err(internal)?;
            }
            turns.retain(|turn| !turn.rows.is_empty());
            let mut revision = blake3::Hasher::new();
            revision
                .update(tip.as_bytes())
                .update(before.as_bytes())
                .update(request.binding.id.as_str().as_bytes());
            for anchor in request.anchors {
                revision.update(&anchor.sequence.to_le_bytes());
            }
            Ok(ReturnedConversation {
                tip,
                revision: revision.finalize().to_hex().to_string(),
                through,
                usage: usage
                    .into_values()
                    .fold(UsageAxisCounts::default(), UsageAxisCounts::added),
                kept_previous,
                turns,
            })
        })
    }
}
