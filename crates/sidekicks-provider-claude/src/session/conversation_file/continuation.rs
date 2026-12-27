//! Take back a released conversation. Compare only its surviving branch and
//! map the missing turns through the same historical mapper as an import.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use sidekicks_platforms::wsl::WslStream;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::{ReturnRead, ReturnedConversation, ReturnedHistory};
use sidekicks_provider::driver::record_reading::RecordComparison;
use sidekicks_provider::driver::session_messages::{WriterRead, conversation_reference};
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_std::file::run_on_blocking_thread;
use tokio::io::AsyncReadExt as _;

use super::chain::{ChainLinks, OrderedRead, scan};
use super::import::append_entry;
use super::record::{ClaudeRecordRows, Prompt, Step};
use super::{ConversationEntry, find_claude_conversation_file};
use crate::DESCRIPTOR;
use crate::delivery::messages::ClaudeMessageFrame;
use crate::inbox::distribution::GuestTerminal;
use crate::inbox::guest::TerminalOperation;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::run::routes::ClaudeBoundRun;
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
            let digest = scan(&mut stream, &self.home, length, visit, internal).await?;
            stream.read_reply::<()>().await.map_err(internal)?;
            return Ok(digest);
        }
        let (file, input, before) = open_record(&self.home, self.session)
            .await
            .map_err(internal)?;
        let digest = scan(input, &file, before.len(), visit, internal).await?;
        unchanged(&file, &before).await.map_err(internal)?;
        Ok(digest)
    }
}

// Retain only the positions. A match on a rewound branch cannot
// authorize an import or suppress turns on the surviving one.
enum Positions {
    Prompt(Prompt),
    Assistant(Vec<Step>),
}

fn positions(
    entry: &ConversationEntry,
    text: &str,
    request: &ReturnRead<'_>,
) -> Result<Option<Positions>, DriverError> {
    if let Some(prompt) = Prompt::of(entry) {
        return Ok(Some(Positions::Prompt(prompt)));
    }
    if entry.entry_type.as_deref() != Some("assistant")
        || entry.links.is_compact_summary == Some(true)
    {
        return Ok(None);
    }
    let mut frame: ClaudeMessageFrame = serde_json::from_str(text).map_err(internal)?;
    if frame.is_synthetic() || frame.is_meta() {
        return Ok(None);
    }
    let mut mapper = ClaudeRecordRows::new(
        request.session_id,
        ClaudeBoundRun {
            run_id: request.binding.run_id,
            binding_id: request.binding.id.clone(),
        },
    );
    let rows = mapper.read(&mut frame, entry, entry.timestamp())?;
    let steps = rows
        .iter()
        .filter_map(|row| Step::of(row, &frame))
        .collect();
    Ok(Some(Positions::Assistant(steps)))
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
            let mut claims = HashMap::new();
            let mut links = ChainLinks::default();
            let before = source
                .scan(|entry, text| {
                    if matches!(entry.entry_type.as_deref(), Some("user" | "assistant"))
                        && entry.session_id.as_deref().is_some_and(|id| id != session)
                    {
                        return Err(damaged());
                    }
                    if let Some(positions) = positions(&entry, text, &request)? {
                        claims.insert(blake3::hash(text.as_bytes()), positions);
                    }
                    links.record(entry, text);
                    Ok(())
                })
                .await?;
            let active = links.active().map_err(internal)?;
            let last = &active.rows.last().ok_or_else(damaged)?.id;
            let mut comparison = RecordComparison::new(request.anchors);
            let mut messages = HashSet::new();
            let mut hash = blake3::Hasher::new();
            hash.update(reference.text().as_str().as_bytes());
            let mut through = 0;
            let mut kept_previous = request.previous.is_none();
            let mut boundary = None;
            for row in &active.rows {
                hash.update(row.digest.as_bytes());
                let previous = !kept_previous
                    && request
                        .previous
                        .is_some_and(|saved| hash.finalize().to_hex().as_str() == saved);
                kept_previous |= previous;
                if comparison.diverged() {
                    continue;
                }
                let matched = match claims.remove(&row.digest) {
                    Some(Positions::Prompt(prompt)) => {
                        messages.clear();
                        prompt.compare(&mut comparison).is_some()
                    }
                    Some(Positions::Assistant(steps)) => {
                        let mut matched = false;
                        for step in steps {
                            matched |= step.shared(&mut comparison, &mut messages);
                        }
                        matched
                    }
                    None => false,
                };
                // Imports consume whole entries. A partly matched frame stays
                // on the disputed side with all of its blocks in original order.
                if (previous || matched) && !comparison.diverged() {
                    boundary = Some(row.id.as_str());
                    through = comparison.through();
                }
            }
            let tip = hash.finalize().to_hex().to_string();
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
