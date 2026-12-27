//! What a running-commands subscriber reads: the whole set once per change it saw, and each
//! command's output from its live tail, read through the subscriber's own cursor, so a slow reader
//! costs nothing past the tails the set already keeps.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::command::{
    AgentCommandSubscribeFrame, COMMAND_OUTPUT_TAIL_BYTES, CommandInputEcho, CommandOutputId,
};
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::content::{
    BodyBlockCut, BodyReadOffsetRefused, BodyWindow, TranscriptBodyReadResponse,
    stored_body_content_of,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use super::{CommandRow, RowWrapper, RunningCommandSets, SessionCommands};

// A session shares this much beyond its live tails. No history survives a command.
const SESSION_PREFIX_BYTES: usize = 16 * 1024 * 1024;

/// A command's live tail: its newest output, cut only at a character boundary, with the offset
/// of its first byte in everything the command printed.
#[derive(Default)]
pub(super) struct OutputRing {
    text: String,
    start: u64,
    pub(super) input_echo: Option<CommandInputEcho>,
}

/// One subscriber's running-commands feed; dropping it ends the subscription.
pub struct RunningCommandFeed {
    sessions: Arc<Mutex<HashMap<SessionId, SessionCommands>>>,
    session_id: SessionId,
    changed: Option<watch::Receiver<()>>,
    sent_version: Option<u64>,
    // How far into each command's output this feed has read.
    cursors: HashMap<CommandOutputId, u64>,
    // The command whose output went last, so the next output frame goes to the one after it.
    last_output: Option<CommandOutputId>,
}

impl Drop for RunningCommandFeed {
    fn drop(&mut self) {
        drop(self.changed.take());
        SessionCommands::prune(&mut lock(&self.sessions), self.session_id);
    }
}

impl RunningCommandFeed {
    pub(super) fn new(
        sessions: Arc<Mutex<HashMap<SessionId, SessionCommands>>>,
        session_id: SessionId,
        changed: watch::Receiver<()>,
    ) -> Self {
        Self {
            sessions,
            session_id,
            changed: Some(changed),
            sent_version: None,
            cursors: HashMap::new(),
            last_output: None,
        }
    }

    // The next frame due: the set when it changed since this feed last sent it, else the output
    // of the next command, in row order after the last one served, that has output unread.
    fn next_frame(&mut self) -> Option<AgentCommandSubscribeFrame> {
        let sessions = lock(&self.sessions);
        let commands = sessions.get(&self.session_id)?;
        if self.sent_version != Some(commands.commands_version) {
            self.sent_version = Some(commands.commands_version);
            self.cursors
                .retain(|id, _| commands.rows.iter().any(|row| row.identity == *id));
            return Some(AgentCommandSubscribeFrame::Commands {
                session_id: self.session_id,
                commands: UniqueList::new(commands.running_commands())
                    .expect("a session's rows name each command once"),
                bridge_waits: commands.waits.foreground(),
                background_children: commands.waits.background(),
            });
        }
        let after = self
            .last_output
            .and_then(|id| commands.output_index(id))
            .map_or(0, |index| index + 1);
        let count = commands.rows.len();
        let row = (0..count)
            .map(|step| &commands.rows[(after + step) % count])
            .find(|row| {
                let cursor = self.cursors.get(&row.identity).copied().unwrap_or(0);
                row.is_started() && cursor < row.output.end()
            })?;
        let command_id = row.start.command_id.clone();
        let cursor = self.cursors.get(&row.identity).copied().unwrap_or(0);
        let data = row.output.read_from(cursor).to_owned();
        self.cursors.insert(row.identity, row.output.end());
        self.last_output = Some(row.identity);
        Some(AgentCommandSubscribeFrame::Output {
            session_id: self.session_id,
            command_id,
            output_id: row.identity,
            end_offset: SafeInt::new(row.output.end()).expect("the output fits a wire byte count"),
            full_output_available: row.output.start == 0,
            data,
        })
    }
}

/// The next frame `feed` sends through a gate of one credit, failing the test after 5 s.
#[cfg(test)]
pub(crate) async fn next_sent_frame(feed: &mut RunningCommandFeed) -> AgentCommandSubscribeFrame {
    let gate = sidekicks_ipc::stream::feed::CreditGate::with_credit(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), feed.next(&gate))
        .await
        .expect("a frame comes")
        .expect("the feed reads")
        .expect("the feed is open")
}

/// The next set `feed` sends in which `holds` holds, skipping output and every other set.
#[cfg(test)]
pub(crate) async fn next_sent_set_where(
    feed: &mut RunningCommandFeed,
    holds: impl Fn(&[sidekicks_contracts::command::RunningCommand]) -> bool,
) -> Vec<sidekicks_contracts::command::RunningCommand> {
    loop {
        if let AgentCommandSubscribeFrame::Commands { commands, .. } = next_sent_frame(feed).await
            && holds(commands.as_slice())
        {
            return commands.as_slice().to_vec();
        }
    }
}

impl SessionCommands {
    // The newest output is always delivered. Retain an older prefix for an explicit
    // read only while complete, with one allocation shared by the tail and the body.
    pub(super) fn publish_output(&mut self, index: usize, data: &str) {
        let available = self
            .rows
            .iter()
            .enumerate()
            .filter(|(other, row)| *other != index && row.output.start == 0)
            .fold(SESSION_PREFIX_BYTES, |left, (_, row)| {
                left.saturating_sub(
                    row.output
                        .text
                        .len()
                        .saturating_sub(COMMAND_OUTPUT_TAIL_BYTES),
                )
            });
        self.rows[index].output.push(data, available);
        self.changed.send_replace(());
    }
}

impl CommandRow {
    // A provider check without a write is not input. A confirmed write consumes one
    // unmasked wait, even when the terminal did not echo the line verbatim.
    pub(super) fn mark_input_echo(&mut self, input: &str) -> bool {
        let Some(start) = self.facts.echo_start.take() else {
            return false;
        };
        if !matches!(self.wrapper, RowWrapper::Paired(_))
            || self.facts.prompt.is_some()
            || self.facts.waiting.is_none_or(|wait| wait.is_echo_off)
            || !self.start.accepts_input
            || self.output.end().saturating_sub(start) > COMMAND_OUTPUT_TAIL_BYTES as u64
        {
            return false;
        }
        let Some(line) = input.strip_suffix('\n') else {
            return false;
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty()
            || line.len() > COMMAND_OUTPUT_TAIL_BYTES
            || line.chars().any(char::is_control)
        {
            return false;
        }
        // Never search for matching text elsewhere in the output. Only the first
        // complete line printed at the observed wait can confirm the input.
        let output = self.output.read_from(start);
        if self.output.end() - output.len() as u64 != start
            || !output
                .strip_prefix(line)
                .is_some_and(|rest| rest.starts_with('\n') || rest.starts_with("\r\n"))
        {
            return false;
        }
        let Some((start_offset, end_offset)) =
            SafeInt::new(start).zip(SafeInt::new(start + line.len() as u64))
        else {
            return false;
        };
        self.output.input_echo = Some(CommandInputEcho {
            start_offset,
            end_offset,
        });
        true
    }
}

impl OutputRing {
    fn push(&mut self, data: &str, available: usize) {
        let limit = if self.start == 0 {
            COMMAND_OUTPUT_TAIL_BYTES + available
        } else {
            2 * COMMAND_OUTPUT_TAIL_BYTES
        };
        // Compact at most once per tail after overflow, even for single-byte writes.
        let length = self.text.len() + data.len();
        if length <= limit {
            self.text.push_str(data);
            return;
        }
        let end = self.end() + data.len() as u64;
        let keep = COMMAND_OUTPUT_TAIL_BYTES.saturating_sub(data.len());
        let mut text = String::with_capacity(2 * COMMAND_OUTPUT_TAIL_BYTES);
        if keep > 0 {
            let cut = self
                .text
                .ceil_char_boundary(self.text.len().saturating_sub(keep));
            text.push_str(&self.text[cut..]);
        }
        let cut = data.ceil_char_boundary(data.len().saturating_sub(COMMAND_OUTPUT_TAIL_BYTES));
        text.push_str(&data[cut..]);
        self.start = end - text.len() as u64;
        self.text = text;
    }

    pub(super) fn end(&self) -> u64 {
        self.start + self.text.len() as u64
    }

    // A subscriber always gets at most one tail, independent of body retention.
    pub(super) fn read_from(&self, cursor: u64) -> &str {
        let from = cursor
            .saturating_sub(self.start)
            .min(self.text.len() as u64);
        let from = usize::try_from(from)
            .expect("a tail's offset fits in memory")
            .max(self.text.len().saturating_sub(COMMAND_OUTPUT_TAIL_BYTES));
        &self.text[self.text.ceil_char_boundary(from)..]
    }
}

impl RunningCommandSets {
    /// One page through the same byte boundary across a live command's read. A command
    /// that has ended, lost its prefix or still holds its output has no complete body.
    /// Refuses offsets inside a character or outside that prefix.
    pub fn read_output(
        &self,
        session_id: SessionId,
        output_id: CommandOutputId,
        end_offset: SafeInt<0>,
        offset: u64,
    ) -> Result<Option<TranscriptBodyReadResponse>, BodyReadOffsetRefused> {
        // Copy only the requested window under the command lock. JSON page sizing
        // and encoding must never hold up a provider publishing more output.
        let (text, start, body_length) = {
            let sessions = self.lock();
            let Some(row) = sessions.get(&session_id).and_then(|commands| {
                commands.rows.iter().find(|row| {
                    row.identity == output_id
                        && row.is_started()
                        && !row.output_held()
                        && row.output.start == 0
                })
            }) else {
                return Ok(None);
            };
            let printed = &row.output.text;
            let Some(body) = usize::try_from(end_offset.get())
                .ok()
                .and_then(|end| printed.get(..end))
            else {
                return Err(BodyReadOffsetRefused {
                    offset: end_offset.get(),
                    body_length: printed.len(),
                });
            };
            let Some(start) = usize::try_from(offset)
                .ok()
                .filter(|start| body.is_char_boundary(*start))
            else {
                return Err(BodyReadOffsetRefused {
                    offset,
                    body_length: body.len(),
                });
            };
            let end = body.floor_char_boundary((start + PAGE_MAX_BYTES).min(body.len()));
            (body[start..end].to_owned(), start, body.len())
        };
        stored_body_content_of(
            Some(end_offset),
            Some(BodyWindow {
                text: &text,
                start,
                body_length,
            }),
            offset,
            BodyBlockCut::NotCut,
        )
        .map(Some)
    }
}

impl Feed for RunningCommandFeed {
    type Emission = AgentCommandSubscribeFrame;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<AgentCommandSubscribeFrame>, HandlerError>> {
        async move {
            loop {
                if gate.ready().await.is_err() {
                    return Ok(None);
                }
                // Marked seen before the read, so a change after it wakes the wait below.
                self.changed
                    .as_mut()
                    .expect("the feed is live")
                    .borrow_and_update();
                if let Some(frame) = self.next_frame() {
                    return Ok(Some(frame));
                }
                if self
                    .changed
                    .as_mut()
                    .expect("the feed is live")
                    .changed()
                    .await
                    .is_err()
                {
                    return Ok(None);
                }
            }
        }
        .boxed()
    }
}
