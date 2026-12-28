//! Take back a released conversation. Compare only its surviving branch and
//! map the missing turns through the same historical mapper as an import.

use std::collections::HashMap;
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
use super::import::{ResponseMatch, append_entry};
use super::record::Positions;
use super::{ConversationEntry, find_claude_conversation_file};
use crate::DESCRIPTOR;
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
            let mut links = ChainLinks::default();
            let before = source
                .scan(|entry, text| {
                    if entry.belongs_to_another_session(session) {
                        return Err(damaged());
                    }
                    links.record(entry, text);
                    Ok(())
                })
                .await?;
            let active = links.active().map_err(internal)?;
            if active.rows.is_empty() {
                return Err(damaged());
            }
            let mut hash = blake3::Hasher::new();
            hash.update(reference.text().as_str().as_bytes());
            let mut previous_tip = None;
            for row in &active.rows {
                hash.update(row.digest.as_bytes());
                if previous_tip.is_none()
                    && request
                        .previous
                        .is_some_and(|saved| hash.finalize().to_hex().as_str() == saved)
                {
                    previous_tip = Some(row.id.as_str());
                }
            }
            let kept_previous = request.previous.is_none() || previous_tip.is_some();
            let tip = hash.finalize().to_hex().to_string();
            let mut positions = Positions::new(RecordComparison::new(request.anchors));
            let mut turns = Vec::new();
            let mut rows = None;
            // None marks an entire response already covered by a prior import
            // or an agreed row, even if that fragment carried no usage itself.
            let mut usage = HashMap::<String, Option<UsageAxisCounts>>::new();
            // Map the complete surviving chain in order. The terminal can
            // finish an existing call in a user frame or an assistant block.
            let mut ordered = OrderedRead::default();
            let after = source
                .scan(|entry, text| {
                    let mut error = None;
                    ordered
                        .take(&active, entry, text, |entry, text| {
                            let agreement = match append_entry(
                                &entry,
                                text,
                                request.session_id,
                                &mut turns,
                                &mut rows,
                                Some(&mut positions),
                            ) {
                                Ok(agreement) => agreement,
                                Err(cause) => {
                                    error = Some(cause);
                                    return Ok(false);
                                }
                            };
                            let imported = previous_tip.is_some();
                            if previous_tip == entry.uuid.as_deref() {
                                previous_tip = None;
                            }
                            match agreement {
                                ResponseMatch::Ignored => {}
                                ResponseMatch::Unmatched if !imported => {
                                    if let Some(reading) = ClaudeStreamFrameRead::read(text)
                                        .and_then(|frame| frame.message_usage())
                                        && let Some(count) = usage
                                            .entry(reading.message_id)
                                            .or_insert(Some(UsageAxisCounts::default()))
                                    {
                                        *count = count.larger(reading.counts);
                                    }
                                }
                                ResponseMatch::Shared | ResponseMatch::Unmatched => {
                                    if let Some(id) = entry.message.and_then(|message| message.id) {
                                        usage.insert(id, None);
                                    }
                                }
                            }
                            Ok(true)
                        })
                        .map_err(internal)?;
                    error.map_or(Ok(()), Err)
                })
                .await?;
            if before != after || !ordered.complete(&active) {
                return Err(damaged());
            }
            let through = positions.comparison.through();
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
                    .flatten()
                    .fold(UsageAxisCounts::default(), UsageAxisCounts::added),
                kept_previous,
                turns,
            })
        })
    }
}
