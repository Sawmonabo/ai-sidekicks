//! A shell's pastes on their way in, each sent in parts. Whether a paste is marked as pasted is
//! fixed at its first part, by whether the program in the shell asked for bracketed paste then. A
//! shell has at most one paste open, which belongs to the connection its first part came through.
//! Any other write that comes while a paste is open, typed keys or a part of another paste, waits
//! behind it in the order it came and goes in after its end mark, so the program reads one start
//! mark, the whole text and one end mark. A paste ends at its last part or at an event: its
//! connection's end, a change of holder to another device or a run, a part of it refused because
//! its connection no longer holds the shell, an interrupt key the terminal turns into a signal, or
//! the shell's end. An interrupt key typed while a paste is open cuts it: the terminal drops the
//! paste's writes not yet begun, the paste's later parts are refused, and its end mark goes in
//! before the key, which the terminal turns into its signal as it reads it, so nothing pasted
//! reaches the program after the key; where the key is no signal it waits behind the whole
//! paste like any other write. A paste whose subscription ends before its last part stays open,
//! and its next part, sent again through the pane's next subscription, continues it. An answer to
//! the program that comes while a marked paste is open waits for its end mark, so it never lands
//! inside the pasted text. Once the shell has ended, no paste opens and no answer waits.

use std::collections::VecDeque;
use std::mem;
use std::sync::Arc;

use bytes::Bytes;
use futures::FutureExt as _;
use memchr::{memchr, memrchr};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::registry::TransportId;
use sidekicks_terminal::{ANSWER_BYTES_LIMIT, PASTE_END_MARK, PasteCut, PastePart};
use tokio::sync::oneshot;

use crate::command::ShellCommand;
use crate::control_lease::ShellConnection;
use crate::write::{ShellWriteInput, WaitingWrite, WriteReceipt, WriteResult};

/// The mark before a bracketed paste.
const PASTE_START: &[u8] = b"\x1b[200~";
/// The last byte of the end mark, the only byte that can complete one.
const PASTE_END_LAST_BYTE: u8 = b'~';

/// Bytes a paste puts on the shell's input, and the answers to the program that waited for them,
/// which go after them: the table queues `bytes` as a write, then each answer as an answer.
#[derive(Debug)]
pub(crate) struct PasteInput {
    /// The bytes for the shell's input, the marks included where they fall.
    pub(crate) bytes: Bytes,
    /// The answers held while the paste was open, oldest first.
    pub(crate) held_answers: Vec<Bytes>,
    /// Where the bytes stand in their paste when they carry its text, so an interrupt key can cut
    /// them while they wait; none for typed keys and a paste's close.
    pub(crate) paste_part: Option<PastePart>,
}

/// One part of a paste, as a write frame carries it.
pub struct ShellPastePart {
    /// The paste the part belongs to, minted by the client.
    pub paste_id: ClientUuid,
    /// The part's zero-based place in this paste.
    pub part_index: u64,
    /// The part's text.
    pub data: String,
    /// Whether this is the paste's last part.
    pub is_last_part: bool,
}

/// One paste across the parts it was sent in. A marked paste is opened once before its first part
/// and closed once after its last, with every end mark inside it removed first, even one split
/// across two parts or one that removing another would form, so the pasted text cannot close the
/// marks early.
struct ShellPaste {
    is_bracketed: bool,
    has_started: bool,
    /// The end of the last part that may still become end marks, held until the next part shows.
    held_text: Vec<u8>,
    /// The answers to the program that came while the paste was open, written after its end mark.
    held_answers: Vec<Bytes>,
    /// The bytes of `held_answers`, which stay within the terminal's bound on waiting answers.
    held_answer_bytes: usize,
    /// Whether a dropped answer was logged since the paste opened.
    has_logged_drop: bool,
}

/// Why the shell dropped a paste part before sending it to the terminal.
#[derive(Clone, Copy)]
pub(crate) enum PasteRefusal {
    /// The paste ended or this is not its next part.
    Ended,
    /// A signal canceled the paste.
    Interrupted,
}

/// A write that came while a paste was open and is not that paste's next part, waiting to go in
/// after the paste's end mark.
pub(crate) struct HeldWrite {
    /// What the write puts on the shell's input.
    pub(crate) input: ShellWriteInput,
    /// Whether the program asked for bracketed paste when the write came, read for a first part.
    pub(crate) is_bracketed: bool,
    /// The device connection that wrote it; none for a run's write.
    pub(crate) writer: Option<ShellConnection>,
    /// Its count among its connection's waiting writes, kept until its bytes go in.
    pub(crate) waiting: Option<WaitingWrite>,
    /// Where its caller waits for the terminal's take.
    pub(crate) taken: oneshot::Sender<WriteReceipt>,
    /// Input from a command row may reach only that job, even after a paste delayed it.
    pub(crate) command: Option<Arc<ShellCommand>>,
}

impl HeldWrite {
    fn refuse_paste(self, reason: PasteRefusal) {
        if self
            .taken
            .send(async move { WriteResult::Refused(reason) }.boxed())
            .is_err()
        {
            tracing::debug!("a held part's caller stopped waiting for its take");
        }
    }

    fn lone_key(&self) -> Option<u8> {
        if let ShellWriteInput::Interrupt(key) = &self.input {
            return Some(*key);
        }
        if let ShellWriteInput::Keys(text) = &self.input
            && let [key] = text.as_bytes()
        {
            return Some(*key);
        }
        None
    }
}

/// Who holds a shell once its holder has changed, as an open paste reads it.
pub(crate) enum HolderAfterChange<'a> {
    /// Nobody: the holding pane closed, its connection ended or a run let go.
    Nobody,
    /// A device, with no run holding through it.
    Device(&'a DeviceId),
    /// An agent's run.
    Run,
}

/// A held write going in now: the bytes it puts on the shell's input and where its caller waits.
pub(crate) struct ReleasedWrite {
    /// Still counted until the terminal takes the write.
    pub(crate) waiting: Option<WaitingWrite>,
    /// What the write puts on the shell's input.
    pub(crate) input: PasteInput,
    /// Where its caller waits for the terminal's take of `input`.
    pub(crate) taken: oneshot::Sender<WriteReceipt>,
    /// Input from a command row may reach only that job, even after a paste delayed it.
    pub(crate) command: Option<Arc<ShellCommand>>,
}

/// The paste a shell has open and the device connection that sent it.
struct OpenPaste {
    paste_id: ClientUuid,
    owner: Option<ShellConnection>,
    next_part: u64,
    paste: ShellPaste,
}

/// A shell's pastes, at most one of them open at a time, and the writes waiting behind it.
#[derive(Default)]
pub(crate) struct ShellPastes {
    open: Option<OpenPaste>,
    /// The writes that came while a paste or a signal check was open, oldest first.
    held: VecDeque<HeldWrite>,
    /// The most recently closed paste, so a duplicate first or only part cannot reopen it.
    ended_paste: Option<ClientUuid>,
    /// The newest paste an interrupt key cut, whose later parts are refused as cut.
    cut_paste: Option<ClientUuid>,
    /// The held key the terminal is checking. Until it answers, even a change of holder
    /// cannot open another paste for that check to cut.
    checking_key: Option<usize>,
    /// Set once the shell takes no more input, after which no paste is kept open.
    is_shell_ended: bool,
}

impl ShellPastes {
    /// The shell cannot change to an agent while a paste or a key check holds earlier input.
    pub(crate) fn is_busy(&self) -> bool {
        self.open.is_some() || !self.held.is_empty()
    }

    /// Whether `input` goes in now: no paste is open, or it is the open paste's next part. Any
    /// other write waits behind the open paste through [`Self::hold`].
    pub(crate) fn goes_now(&self, input: &ShellWriteInput) -> bool {
        if self.is_shell_ended {
            return true;
        }
        if self.checking_key.is_some() {
            return false;
        }
        match (&self.open, input) {
            (_, ShellWriteInput::Interrupt(_)) => false,
            (None, _) => true,
            (Some(open), ShellWriteInput::Paste(part)) => open.paste_id == part.paste_id,
            (Some(_), ShellWriteInput::Keys(_)) => false,
        }
    }

    /// Only a first part may open a paste. A tail can arrive after a cut or a stream
    /// change even when the client has not yet received any of the earlier receipts.
    pub(crate) fn refusal_for(
        &self,
        input: &ShellWriteInput,
        writer: Option<&ShellConnection>,
    ) -> Option<PasteRefusal> {
        let ShellWriteInput::Paste(part) = input else {
            return None;
        };
        if self.is_shell_ended {
            return None;
        }
        if self.is_cut(&part.paste_id) {
            return Some(PasteRefusal::Interrupted);
        }
        let is_next = match self.open.as_ref() {
            None => part.part_index == 0 && !self.has_ended(&part.paste_id),
            Some(open) => {
                open.paste_id == part.paste_id
                    && open.next_part == part.part_index
                    && open.owner.as_ref() == writer
            }
        };
        (!is_next).then_some(PasteRefusal::Ended)
    }

    /// Keeps `write` behind the open paste, after every write already waiting there. Answers the
    /// key the terminal is to check when `write` is a lone key and no check is under way, after
    /// which every write waits until [`Self::finish_cut`].
    pub(crate) fn hold(&mut self, write: HeldWrite) -> Option<u8> {
        let key = write.lone_key().filter(|_| self.checking_key.is_none());
        if key.is_some() {
            self.checking_key = Some(self.held.len());
        }
        self.held.push_back(write);
        key
    }

    /// Ends the check of an interrupt key with what the terminal did, then the held writes that go
    /// in now: a kept paste goes on, its held parts first; a cut one closes with its end mark when
    /// any of it reached the program, its held parts are answered as cut, and the key goes in
    /// after the mark with the writes held beside it.
    /// A kept paste also asks for the next lone key typed while this check ran.
    pub(crate) fn finish_cut(
        &mut self,
        cut: PasteCut,
    ) -> (Option<PasteInput>, Vec<ReleasedWrite>, Option<u8>) {
        let checked = self
            .checking_key
            .take()
            .expect("only a held key starts a check");
        if self.is_shell_ended {
            return (None, Vec::new(), None);
        }
        let mut next = checked + 1;
        if let ShellWriteInput::Interrupt(key) = self.held[checked].input {
            if cut == PasteCut::Kept {
                let plain = self.held.remove(checked).expect("the checked key is held");
                if plain
                    .taken
                    .send(async { WriteResult::InOrder }.boxed())
                    .is_err()
                {
                    tracing::debug!("a plain key's caller stopped waiting");
                }
                next = checked;
            } else {
                self.held[checked].input = ShellWriteInput::Keys(char::from(key).to_string());
            }
        }
        let closing = match cut {
            PasteCut::Kept => None,
            PasteCut::Cut { needs_end_mark } => {
                let paste = self.open.take().map(|open| {
                    self.cut_paste = Some(open.paste_id);
                    open.paste
                });
                // Another pane's paste may be waiting in full behind this one. Drop
                // earlier held parts too, leaving writes after the key in their places.
                next -= self.discard_pastes(PasteRefusal::Interrupted, |index, _| index < checked);
                // The earlier paste may already be complete here and still queued at the PTY.
                paste
                    .unwrap_or_else(|| ShellPaste::new(false))
                    .cut(needs_end_mark)
            }
        };
        let check = self
            .held
            .iter()
            .enumerate()
            .skip(next)
            .find_map(|(index, held)| {
                if self.open.is_some() || matches!(held.input, ShellWriteInput::Interrupt(_)) {
                    held.lone_key().map(|key| (index, key))
                } else {
                    None
                }
            });
        if let Some((index, key)) = check {
            self.checking_key = Some(index);
            return (closing, Vec::new(), Some(key));
        }
        (closing, self.release_held(), None)
    }

    /// What one write that goes now puts on the shell's input. `is_bracketed`, whether the program
    /// asked for bracketed paste, is read only for a first part; the caller reads it from the
    /// screen before it takes the lock it keeps these pastes under, since the screen's answers
    /// reach [`Self::hold_answer`] under the screen's lock. `writer` names the device connection
    /// that wrote it, none for a run.
    pub(crate) fn encode(
        &mut self,
        input: ShellWriteInput,
        is_bracketed: bool,
        writer: Option<ShellConnection>,
    ) -> PasteInput {
        match input {
            ShellWriteInput::Keys(text) => PasteInput {
                bytes: Bytes::from(text),
                held_answers: Vec::new(),
                paste_part: None,
            },
            ShellWriteInput::Interrupt(key) => PasteInput {
                bytes: Bytes::from(vec![key]),
                held_answers: Vec::new(),
                paste_part: None,
            },
            ShellWriteInput::Paste(part) => self.encode_part(part, is_bracketed, writer),
        }
    }

    /// The held writes that go in now, in order: once the open paste has ended, each in the order
    /// it came, until one opens a paste of its own, after which only that paste's own parts go.
    pub(crate) fn release_held(&mut self) -> Vec<ReleasedWrite> {
        if self.checking_key.is_some() && !self.is_shell_ended {
            return Vec::new();
        }
        let mut released = Vec::new();
        while let Some(index) = self.held.iter().position(|held| self.goes_now(&held.input)) {
            let held = self
                .held
                .remove(index)
                .expect("the position was found among the held writes");
            if let Some(reason) = self.refusal_for(&held.input, held.writer.as_ref()) {
                held.refuse_paste(reason);
                continue;
            }
            released.push(ReleasedWrite {
                input: self.encode(held.input, held.is_bracketed, held.writer),
                taken: held.taken,
                command: held.command,
                waiting: held.waiting,
            });
        }
        released
    }

    /// What closes the open paste, whichever pane it came through, then the held writes that go
    /// in after its end mark; no close when none is open or it has no marks.
    pub(crate) fn close(&mut self) -> (Option<PasteInput>, Vec<ReleasedWrite>) {
        let closing = self.open.take().and_then(|open| open.paste.close());
        (closing, self.release_held())
    }

    /// What closes the open paste when the connection `transport_id`, which sent it, ended, then
    /// the held writes that go in after it.
    pub(crate) fn close_for(
        &mut self,
        transport_id: TransportId,
    ) -> (Option<PasteInput>, Vec<ReleasedWrite>) {
        self.discard_pastes(PasteRefusal::Ended, |_, writer| {
            writer.is_some_and(|owner| owner.transport_id == transport_id)
        });
        if self.open.as_ref().is_some_and(|open| {
            open.owner
                .as_ref()
                .is_some_and(|owner| owner.transport_id == transport_id)
        }) {
            return self.end_open();
        }
        (None, Vec::new())
    }

    /// What closes the open paste at a change of holder, then the held writes that go in after
    /// its end mark: any change ends it but a release to nobody, after which its pane's next
    /// subscription continues it, and a take back by the device that sent it; a part of it the
    /// lease then refuses ends it through [`Self::end_refused`].
    pub(crate) fn close_at_holder_change(
        &mut self,
        after: &HolderAfterChange<'_>,
    ) -> (Option<PasteInput>, Vec<ReleasedWrite>) {
        let keep = |owner: Option<&ShellConnection>| match after {
            HolderAfterChange::Nobody => true,
            HolderAfterChange::Device(device_id) => {
                owner.is_some_and(|owner| owner.device_id == **device_id)
            }
            HolderAfterChange::Run => false,
        };
        self.discard_pastes(PasteRefusal::Ended, |_, writer| !keep(writer));
        if self
            .open
            .as_ref()
            .is_some_and(|open| keep(open.owner.as_ref()))
        {
            return (None, Vec::new());
        }
        self.end_open()
    }

    /// What closes the open paste when it is `paste_id`, a part of which the lease refused because
    /// its connection no longer holds the shell, then the held writes that go in after it; none
    /// when another paste or none is open.
    pub(crate) fn end_refused(
        &mut self,
        paste_id: &ClientUuid,
        transport_id: TransportId,
    ) -> Option<(Option<PasteInput>, Vec<ReleasedWrite>)> {
        let is_open = self.open.as_ref().is_some_and(|open| {
            open.paste_id == *paste_id
                && open
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owner.transport_id == transport_id)
        });
        is_open.then(|| self.end_open())
    }

    /// Whether the paste `paste_id` just ended, so a duplicate first part is refused too.
    pub(crate) fn has_ended(&self, paste_id: &ClientUuid) -> bool {
        self.ended_paste.as_ref() == Some(paste_id)
    }

    /// Whether an interrupt key cut the paste `paste_id`, so any later part of it is refused as
    /// cut.
    pub(crate) fn is_cut(&self, paste_id: &ClientUuid) -> bool {
        self.cut_paste.as_ref() == Some(paste_id)
    }

    // A held first part must not open a new paste after its owner left or lost control.
    // The key being checked stays held, with its index adjusted for any dropped writes.
    fn discard_pastes(
        &mut self,
        reason: PasteRefusal,
        mut discard: impl FnMut(usize, Option<&ShellConnection>) -> bool,
    ) -> usize {
        let mut dropped = 0;
        let checking = self.checking_key;
        for (index, write) in mem::take(&mut self.held).into_iter().enumerate() {
            if matches!(write.input, ShellWriteInput::Paste(_))
                && discard(index, write.writer.as_ref())
            {
                if let Some(key) = &mut self.checking_key
                    && checking.is_some_and(|checked| index < checked)
                {
                    *key -= 1;
                }
                dropped += 1;
                write.refuse_paste(reason);
            } else {
                self.held.push_back(write);
            }
        }
        dropped
    }

    // Ends the open paste before its last part, so its later parts are refused as ended.
    fn end_open(&mut self) -> (Option<PasteInput>, Vec<ReleasedWrite>) {
        if let Some(open) = &self.open {
            self.ended_paste = Some(open.paste_id.clone());
        }
        self.close()
    }

    // What one part puts on the shell's input. The caller hands over a part only when no paste is
    // open or it is the open paste's next part.
    fn encode_part(
        &mut self,
        part: ShellPastePart,
        is_bracketed: bool,
        writer: Option<ShellConnection>,
    ) -> PasteInput {
        let (mut paste, owner, is_first) = match self.open.take() {
            Some(open) => (open.paste, open.owner, false),
            None => (ShellPaste::new(is_bracketed), writer, true),
        };
        let mut input = paste.encode_part(part.data, part.is_last_part);
        input.paste_part = Some(PastePart {
            is_first,
            is_bracketed: paste.is_bracketed,
        });
        if part.is_last_part {
            self.ended_paste = Some(part.paste_id);
        } else if !self.is_shell_ended {
            self.open = Some(OpenPaste {
                paste_id: part.paste_id,
                next_part: part.part_index + 1,
                owner,
                paste,
            });
        }
        input
    }

    /// Holds an answer to the program until the open paste's end mark when that paste is marked
    /// as pasted, the close carrying it after the mark, and drops one past the terminal's bound on
    /// waiting answers; hands `answer` back for the caller to queue when no marked paste is open.
    pub(crate) fn hold_answer(&mut self, answer: Bytes) -> Option<Bytes> {
        match &mut self.open {
            Some(open) => open.paste.hold_answer(answer),
            None => Some(answer),
        }
    }

    /// Forgets the open paste and the answers it held, for a shell that takes no more input, and
    /// keeps no paste open after: a later part's bytes still go to the write, which finds the shell
    /// ended, and every answer is handed back. Answers every held write, to be handed over in
    /// order, so the terminal answers each as it answers any write after the shell's end.
    pub(crate) fn clear(&mut self) -> Vec<ReleasedWrite> {
        self.open = None;
        self.is_shell_ended = true;
        self.release_held()
    }

    /// Whether a paste is open.
    #[cfg(test)]
    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }
}

impl ShellPaste {
    fn new(is_bracketed: bool) -> Self {
        Self {
            is_bracketed,
            has_started: false,
            held_text: Vec::new(),
            held_answers: Vec::new(),
            held_answer_bytes: 0,
            has_logged_drop: false,
        }
    }

    /// The bytes one part puts on the shell's input, the marks included where they fall; the last
    /// part carries the answers that waited for the end mark.
    fn encode_part(&mut self, data: String, is_last_part: bool) -> PasteInput {
        if !self.is_bracketed {
            return PasteInput {
                bytes: Bytes::from(data),
                held_answers: Vec::new(),
                paste_part: None,
            };
        }
        let mut input = Vec::with_capacity(
            PASTE_START.len() + self.held_text.len() + data.len() + PASTE_END_MARK.len(),
        );
        if !self.has_started {
            input.extend_from_slice(PASTE_START);
            self.has_started = true;
        }
        let pasted_from = input.len();
        input.append(&mut self.held_text);
        append_without_end_marks(&mut input, pasted_from, data.as_bytes());
        if is_last_part {
            input.extend_from_slice(PASTE_END_MARK);
            return PasteInput {
                bytes: Bytes::from(input),
                held_answers: self.take_held_answers(),
                paste_part: None,
            };
        }
        let held_length = pending_end_marks_length(&input[pasted_from..]);
        self.held_text = input.split_off(input.len() - held_length);
        PasteInput {
            bytes: Bytes::from(input),
            held_answers: Vec::new(),
            paste_part: None,
        }
    }

    /// The bytes that close a paste whose last part never came: what it held, its end mark and
    /// the answers that waited for it; none for a paste with no marks.
    fn close(mut self) -> Option<PasteInput> {
        if !self.is_bracketed {
            return None;
        }
        let mut closing = mem::take(&mut self.held_text);
        closing.extend_from_slice(PASTE_END_MARK);
        Some(PasteInput {
            bytes: Bytes::from(closing),
            held_answers: self.take_held_answers(),
            paste_part: Some(PastePart {
                is_first: false,
                is_bracketed: true,
            }),
        })
    }

    /// The end mark the terminal still owes, then any answers held behind the paste.
    fn cut(mut self, needs_end_mark: Option<bool>) -> Option<PasteInput> {
        let bytes = if needs_end_mark.unwrap_or(self.is_bracketed) {
            Bytes::from_static(PASTE_END_MARK)
        } else {
            Bytes::new()
        };
        let held_answers = self.take_held_answers();
        (!bytes.is_empty() || !held_answers.is_empty()).then_some(PasteInput {
            // The mark belongs to the interrupted paste. A signal sent around a blocked PTY
            // must discard it with the unwritten text.
            paste_part: (!bytes.is_empty()).then_some(PastePart {
                is_first: false,
                is_bracketed: true,
            }),
            bytes,
            held_answers,
        })
    }

    /// Holds `answer` until the end mark when the paste is marked, dropping it once the held
    /// answers would pass the terminal's bound; hands it back when the paste holds none.
    fn hold_answer(&mut self, answer: Bytes) -> Option<Bytes> {
        if !self.is_bracketed {
            return Some(answer);
        }
        if self.held_answer_bytes + answer.len() > ANSWER_BYTES_LIMIT {
            if !mem::replace(&mut self.has_logged_drop, true) {
                tracing::warn!(
                    limit = ANSWER_BYTES_LIMIT,
                    "a program asked its terminal more than it read while a paste was open, so \
                     later answers are dropped"
                );
            }
            return None;
        }
        self.held_answer_bytes += answer.len();
        self.held_answers.push(answer);
        None
    }

    fn take_held_answers(&mut self) -> Vec<Bytes> {
        self.held_answer_bytes = 0;
        self.has_logged_drop = false;
        mem::take(&mut self.held_answers)
    }
}

/// Appends `text` to `input`, removing every end mark that forms in `input` from `pasted_from` on,
/// nested ones included, in one pass: an end mark ends in `~`, so each `~` appended is checked for
/// one completed at the tail. `input` holds none from `pasted_from` on when called.
fn append_without_end_marks(input: &mut Vec<u8>, pasted_from: usize, text: &[u8]) {
    let mut rest = text;
    while let Some(at) = memchr(PASTE_END_LAST_BYTE, rest) {
        input.extend_from_slice(&rest[..=at]);
        if input.len() - pasted_from >= PASTE_END_MARK.len() && input.ends_with(PASTE_END_MARK) {
            input.truncate(input.len() - PASTE_END_MARK.len());
        }
        rest = &rest[at + 1..];
    }
    input.extend_from_slice(rest);
}

/// The longest end of `pasted` a later part could still turn into end marks: a run of unfinished
/// end marks, each a proper prefix of one beginning at its escape, since a later part that
/// finishes the innermost removes it and joins the one before it to what follows.
fn pending_end_marks_length(pasted: &[u8]) -> usize {
    let mut held_from = pasted.len();
    while let Some(start) = memrchr(PASTE_END_MARK[0], &pasted[..held_from]) {
        let unfinished = &pasted[start..held_from];
        if unfinished.len() < PASTE_END_MARK.len() && PASTE_END_MARK.starts_with(unfinished) {
            held_from = start;
        } else {
            break;
        }
    }
    pasted.len() - held_from
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use sidekicks_contracts::wire::id::ClientUuid;
    use sidekicks_terminal::ANSWER_BYTES_LIMIT;

    use super::{PasteInput, ShellPastePart, ShellPastes};

    const PASTE_ID: &str = "0192f3a4-5b6c-7d8e-9f01-23456789abcd";

    fn part(part_index: u64, data: &str, is_last_part: bool) -> ShellPastePart {
        ShellPastePart {
            paste_id: ClientUuid::new(PASTE_ID.to_owned()).expect("the paste id is a UUID"),
            data: data.to_owned(),
            part_index,
            is_last_part,
        }
    }

    /// The input's bytes, then its held answers, in the order the table queues them.
    fn queued(input: PasteInput) -> Vec<u8> {
        [input.bytes]
            .into_iter()
            .chain(input.held_answers)
            .flat_map(|bytes| bytes.to_vec())
            .collect()
    }

    #[test]
    fn a_split_paste_cannot_end_early_and_holds_answers_until_it_closes() {
        let mut pastes = ShellPastes::default();
        let answer = Bytes::from_static(b"\x1b[1;1R");
        assert_eq!(pastes.hold_answer(answer.clone()), Some(answer.clone()));

        let first = queued(pastes.encode_part(part(0, "a\x1b[20\x1b[2", false), true, None));
        let middle = queued(pastes.encode_part(part(1, "01~1~", false), true, None));
        assert_eq!(pastes.hold_answer(answer.clone()), None);
        let last = queued(pastes.encode_part(part(2, "b\x1b[201~c\x1b[20x", true), true, None));

        assert_eq!(first, b"\x1b[200~a");
        assert_eq!(middle, b"");
        assert_eq!(last, b"bc\x1b[20x\x1b[201~\x1b[1;1R");
        assert_eq!(pastes.hold_answer(answer.clone()), Some(answer));
    }

    #[test]
    fn drops_held_answers_past_the_terminals_bound() {
        let mut pastes = ShellPastes::default();
        let answer = Bytes::from_static(b"\x1b[?1;2c");
        let fitting = ANSWER_BYTES_LIMIT / answer.len();
        pastes.encode_part(part(0, "a", false), true, None);

        for _ in 0..fitting + 10 {
            assert_eq!(pastes.hold_answer(answer.clone()), None);
        }
        let closing = pastes
            .close()
            .0
            .expect("a marked paste closes with its end mark");

        assert_eq!(closing.bytes, Bytes::from_static(b"\x1b[201~"));
        assert_eq!(closing.held_answers.len(), fitting);
    }
}
