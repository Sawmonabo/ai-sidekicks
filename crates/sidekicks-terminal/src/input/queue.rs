//! A terminal's writes in order: each write and answer joins one intake as it is handed over, and
//! the read loop takes them into a queue bounded in bytes, writing the head as the terminal takes
//! input.

use std::collections::VecDeque;
use std::error::Error;
use std::io;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot};

use crate::input::answers::AnswerBytes;

/// The most bytes a terminal's write queue takes: a write is taken from the intake while the queue
/// holds fewer, so a write of any size is taken whole once there is room.
pub(crate) const WRITE_QUEUE_BYTES: usize = 64 * 1024;

/// Why a write to a terminal was not made.
#[derive(Debug, thiserror::Error)]
pub enum TerminalWriteError {
    /// The terminal was closed before the write was made.
    #[error("the terminal closed before this write")]
    Closed,
    /// The terminal's input ended, its other side having hung up, before the write was made.
    #[error("the terminal's input ended before this write")]
    Ended,
    /// The system refused the write.
    #[error("the write to the terminal failed")]
    Failed(#[source] Arc<io::Error>),
    /// The write carried part of a paste an interrupt key cut before the write was made.
    #[error("an interrupt key cut the paste this write carried")]
    PasteCut,
}

/// The mark that ends a bracketed paste, which a paste an interrupt key cut still owes once any of
/// it went in.
pub const PASTE_END_MARK: &[u8] = b"\x1b[201~";

/// Where a write that carries a paste's text stands in its paste, so an interrupt key can cut the
/// paste's unwritten rest and write the end mark it then owes.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
pub struct PastePart {
    /// Whether this is the paste's first write, which carries its start mark when it is marked.
    pub is_first: bool,
    /// Whether the paste is marked as pasted, so a cut after any of it went in owes its end mark.
    pub is_bracketed: bool,
}

/// What an interrupt key did to the paste whose writes wait in a terminal's queue.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteCut {
    /// The terminal's settings do not turn the key into a signal, so the paste is kept whole.
    Kept,
    /// Every paste write not yet begun was dropped.
    Cut {
        /// Whether the oldest paste had started, so a bracketed paste still needs its end mark.
        is_begun: bool,
    },
}

/// The answer a write is waiting for: taken or written, or the error that left it unwritten.
pub(crate) type WriteAnswer = oneshot::Sender<Result<(), TerminalWriteError>>;

/// The intake every write and answer of one terminal joins, in the order they are handed over;
/// unbounded, since a write joins it at once under its caller's lock, and bounded in practice by
/// the callers' own windows and the answers' bound.
pub(crate) type WriteIntake = mpsc::UnboundedSender<QueuedWrite>;

/// One write in a terminal's intake, in the order it was handed over: its bytes, who waits for
/// its take into the queue or for its last byte, the answer bytes it holds against the answers'
/// bound while it is not written, for a key that may go as a signal, its claim, and for a paste's
/// text, its place in the paste.
pub(crate) struct QueuedWrite {
    bytes: Bytes,
    taken: Option<WriteAnswer>,
    written: Option<WriteAnswer>,
    answer_bytes: Option<AnswerBytes>,
    signal_key: Option<Arc<SignalKeyClaim>>,
    paste_part: Option<PastePart>,
}

/// Where a key that may go as a signal stands.
enum SignalKeyState {
    /// Not yet written: the take's answer until the queue takes the key or it goes as its signal,
    /// and whether it may still go as one.
    Unwritten {
        taken: Option<WriteAnswer>,
        may_signal: bool,
    },
    /// Sent as its signal, so it is never written.
    Signaled,
    /// Written to the terminal.
    Written,
    /// Left unwritten by a failed write or the terminal's stop, so it never goes as its signal.
    Refused,
}

/// One key handed over alone, which the terminal's settings may turn into a signal: while it is
/// not yet written and the terminal refuses input, the read loop sends it as that signal, so it
/// reaches a program that reads none of its input; otherwise it is written in its place in line.
pub(crate) struct SignalKeyClaim {
    state: Mutex<SignalKeyState>,
}

/// What the queue finds when it reaches a signal key in line.
enum KeyInLine {
    /// The key went as its signal, or was refused, so it is not written.
    Settled,
    /// The key is written in its place; its take, unless already answered, is answered here.
    Waiting(Option<WriteAnswer>),
}

/// One write waiting for the terminal, and how much of it is written.
struct PendingWrite {
    bytes: Bytes,
    written: usize,
    answer: Option<WriteAnswer>,
    /// Held until the write leaves the queue; dropped with it.
    answer_bytes: Option<AnswerBytes>,
    signal_key: Option<Arc<SignalKeyClaim>>,
    paste_part: Option<PastePart>,
    /// For the end mark a cut paste owes, the key that cut it: dropped unwritten when that key
    /// goes as its signal first, so no stray mark reaches the program after it.
    cut_by: Option<Arc<SignalKeyClaim>>,
}

/// Why a queue takes no more writes.
#[derive(Clone, Copy)]
enum WriteStop {
    Closed,
    Ended,
}

/// A terminal's writes in order, the head the one in flight; each is answered once all its bytes
/// are written, or with the error that left it unwritten.
pub(crate) struct WriteQueue {
    pending: VecDeque<PendingWrite>,
    /// The bytes the waiting writes still hold.
    pending_byte_count: usize,
    stop: Option<WriteStop>,
}

impl WriteQueue {
    /// An open queue holding no write.
    pub(crate) fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            pending_byte_count: 0,
            stop: None,
        }
    }

    /// Whether the queue takes another write: it holds fewer than [`WRITE_QUEUE_BYTES`] bytes.
    pub(crate) fn has_room(&self) -> bool {
        self.pending_byte_count < WRITE_QUEUE_BYTES
    }

    /// Takes writes from `intake` in order while the queue has room, answering each one's take.
    pub(crate) fn take_from(&mut self, intake: &mut mpsc::UnboundedReceiver<QueuedWrite>) {
        while self.has_room()
            && let Ok(write) = intake.try_recv()
        {
            self.push(write);
        }
    }

    /// Queues `write` behind every earlier write and answers its take; once the queue is closed
    /// or ended the write is answered with that error at once, and an empty write is answered
    /// written at once.
    fn push(&mut self, write: QueuedWrite) {
        let QueuedWrite {
            bytes,
            mut taken,
            written,
            answer_bytes,
            signal_key,
            paste_part,
        } = write;
        if let Some(claim) = &signal_key {
            let KeyInLine::Waiting(waiting) = claim.take_in_line() else {
                return;
            };
            taken = waiting;
        }
        if let Some(stop) = self.stop {
            if let Some(claim) = &signal_key {
                claim.mark_refused();
            }
            if let Some(taken) = taken {
                answer_write(taken, Err(stop.error()));
            }
            if let Some(written) = written {
                answer_write(written, Err(stop.error()));
            }
            return;
        }
        if let Some(taken) = taken {
            answer_write(taken, Ok(()));
        }
        if bytes.is_empty() {
            if let Some(written) = written {
                answer_write(written, Ok(()));
            }
            return;
        }
        self.pending_byte_count += bytes.len();
        self.pending.push_back(PendingWrite {
            bytes,
            written: 0,
            answer: written,
            answer_bytes,
            signal_key,
            paste_part,
            cut_by: None,
        });
    }

    /// The bytes of the head write not yet written; `None` with no write waiting.
    pub(crate) fn pending_bytes(&self) -> Option<&[u8]> {
        self.pending
            .front()
            .map(|write| &write.bytes[write.written..])
    }

    /// Records that `written` bytes of the head write were written, answering it once it is whole;
    /// `written` is at most what [`Self::pending_bytes`] gave.
    pub(crate) fn advance(&mut self, written: usize) {
        let mut head = self
            .pending
            .pop_front()
            .expect("a write is advanced only after its pending bytes were offered");
        head.written += written;
        self.pending_byte_count -= written;
        if head.written < head.bytes.len() {
            self.pending.push_front(head);
            return;
        }
        if let Some(claim) = &head.signal_key {
            claim.mark_written();
        }
        if let Some(answer_bytes) = &head.answer_bytes {
            answer_bytes.count_written();
        }
        if let Some(answer) = head.answer {
            answer_write(answer, Ok(()));
        }
    }

    /// Drops the keys that went as their signals while they waited, unwritten, in the queue, and
    /// the end marks those keys owed and that are not begun.
    pub(crate) fn drop_signaled_keys(&mut self) {
        let mut dropped = 0;
        self.pending.retain(|write| {
            let is_signaled = write
                .signal_key
                .as_ref()
                .is_some_and(|claim| claim.is_signaled())
                || (write.written == 0
                    && write
                        .cut_by
                        .as_ref()
                        .is_some_and(|claim| claim.is_signaled()));
            if is_signaled {
                dropped += write.bytes.len() - write.written;
            }
            !is_signaled
        });
        self.pending_byte_count -= dropped;
    }

    /// Cuts the paste whose writes wait, for an interrupt key the terminal turns into a signal:
    /// drops every write of it not yet begun, here and in `intake`, answering each one still
    /// waiting for its take [`TerminalWriteError::PasteCut`], and takes every other write in
    /// `intake` in order whatever the room, since none of them may pass the cut. A write partly
    /// written stays whole, so the bytes on their way end where they stand.
    pub(crate) fn cut_paste(
        &mut self,
        intake: &mut mpsc::UnboundedReceiver<QueuedWrite>,
    ) -> PasteCut {
        let mut oldest_dropped: Option<PastePart> = None;
        let mut dropped = 0;
        let mut is_head = true;
        self.pending.retain_mut(|write| {
            let is_in_flight = mem::take(&mut is_head) && write.written > 0;
            let Some(part) = write.paste_part.filter(|_| !is_in_flight) else {
                return true;
            };
            oldest_dropped = oldest_dropped.or(Some(part));
            dropped += write.bytes.len() - write.written;
            if let Some(answer) = write.answer.take() {
                answer_write(answer, Err(TerminalWriteError::PasteCut));
            }
            false
        });
        self.pending_byte_count -= dropped;
        while let Ok(write) = intake.try_recv() {
            match write.paste_part {
                Some(part) => {
                    oldest_dropped = oldest_dropped.or(Some(part));
                    for answer in [write.taken, write.written].into_iter().flatten() {
                        answer_write(answer, Err(TerminalWriteError::PasteCut));
                    }
                }
                None => self.push(write),
            }
        }
        PasteCut::Cut {
            is_begun: oldest_dropped.is_none_or(|part| !part.is_first),
        }
    }

    /// Takes writes from `intake` in order through the key `claim` answers, whatever the room, so
    /// that key's cut sees every write ahead of it; nothing when the key is settled or queued.
    pub(crate) fn take_through(
        &mut self,
        claim: &Arc<SignalKeyClaim>,
        intake: &mut mpsc::UnboundedReceiver<QueuedWrite>,
    ) {
        if claim.is_settled() || self.position_of(claim).is_some() {
            return;
        }
        while let Ok(write) = intake.try_recv() {
            let is_key = write
                .signal_key
                .as_ref()
                .is_some_and(|queued| Arc::ptr_eq(queued, claim));
            self.push(write);
            if is_key {
                return;
            }
        }
    }

    /// Whether a paste write not yet begun waits ahead of the key `claim` answers.
    pub(crate) fn has_paste_write_before(&self, claim: &Arc<SignalKeyClaim>) -> bool {
        self.position_of(claim).is_some_and(|key_at| {
            self.pending
                .iter()
                .take(key_at)
                .enumerate()
                .any(|(at, write)| write.paste_part.is_some() && !(at == 0 && write.written > 0))
        })
    }

    /// Cuts the paste writes not yet begun ahead of the key `claim` answers, a key the terminal
    /// turns into a signal, answering each one still waiting [`TerminalWriteError::PasteCut`], and
    /// puts the end mark the oldest of them owes just before the key, so nothing pasted and no
    /// open paste is left after it. A write partly written stays whole.
    pub(crate) fn cut_paste_before(&mut self, claim: &Arc<SignalKeyClaim>) {
        let Some(key_at) = self.position_of(claim) else {
            return;
        };
        let mut oldest_dropped: Option<PastePart> = None;
        let mut dropped = 0;
        let mut at = 0;
        self.pending.retain_mut(|write| {
            let is_cut =
                at < key_at && !(at == 0 && write.written > 0) && write.paste_part.is_some();
            at += 1;
            if !is_cut {
                return true;
            }
            oldest_dropped = oldest_dropped.or(write.paste_part);
            dropped += write.bytes.len() - write.written;
            if let Some(answer) = write.answer.take() {
                answer_write(answer, Err(TerminalWriteError::PasteCut));
            }
            false
        });
        self.pending_byte_count -= dropped;
        if oldest_dropped.is_some_and(|part| !part.is_first && part.is_bracketed) {
            let key_at = self
                .position_of(claim)
                .expect("the key stays in line through its cut");
            self.pending_byte_count += PASTE_END_MARK.len();
            self.pending.insert(
                key_at,
                PendingWrite {
                    bytes: Bytes::from_static(PASTE_END_MARK),
                    written: 0,
                    answer: None,
                    answer_bytes: None,
                    signal_key: None,
                    paste_part: None,
                    cut_by: Some(Arc::clone(claim)),
                },
            );
        }
    }

    fn position_of(&self, claim: &Arc<SignalKeyClaim>) -> Option<usize> {
        self.pending.iter().position(|write| {
            write
                .signal_key
                .as_ref()
                .is_some_and(|queued| Arc::ptr_eq(queued, claim))
        })
    }

    /// Answers every waiting write, a partly written one included, as closed, and every later one.
    pub(crate) fn close(&mut self) {
        self.stop_with(WriteStop::Closed);
    }

    /// Answers every waiting write, a partly written one included, as ended, and every later one.
    pub(crate) fn end(&mut self) {
        self.stop_with(WriteStop::Ended);
    }

    /// Answers every waiting write with `error`, shared among them, and settles every key among
    /// them as refused; later writes are taken as before.
    pub(crate) fn fail(&mut self, error: io::Error) {
        let error = Arc::new(error);
        self.refuse_pending(|| TerminalWriteError::Failed(Arc::clone(&error)));
    }

    fn stop_with(&mut self, stop: WriteStop) {
        self.stop = Some(stop);
        self.refuse_pending(|| stop.error());
    }

    /// Drops every waiting write unwritten, answering each with `error()` and settling each key
    /// as refused, so none goes as its signal later.
    fn refuse_pending(&mut self, error: impl Fn() -> TerminalWriteError) {
        self.pending_byte_count = 0;
        for write in self.pending.drain(..) {
            if let Some(claim) = &write.signal_key {
                claim.mark_refused();
            }
            if let Some(answer) = write.answer {
                answer_write(answer, Err(error()));
            }
        }
    }
}

/// A write handed to the PTY owner and the resources held until it answers.
pub(crate) struct Delivery {
    /// The original bytes, including any bracketed paste markers.
    pub(crate) bytes: Bytes,
    /// Which part of a paste this write belongs to.
    pub(crate) part: Option<PastePart>,
    /// Whether to wait for the write itself or only for admission to the PTY queue.
    pub(crate) wait_until_written: bool,
    /// The caller waiting for that milestone.
    pub(crate) answer: Option<WriteAnswer>,
    /// A terminal-generated answer's share of the waiting-byte limit.
    pub(crate) held: Option<AnswerBytes>,
}

impl QueuedWrite {
    /// Move the payload and its waiters to the distribution's PTY. A lone key is claimed
    /// by the PTY there, since only that PTY knows the foreground program's signal settings.
    pub(crate) fn into_delivery(self) -> Delivery {
        let taken = self
            .signal_key
            .and_then(|claim| match claim.take_in_line() {
                KeyInLine::Waiting(answer) => answer,
                KeyInLine::Settled => None,
            })
            .or(self.taken);
        Delivery {
            bytes: self.bytes,
            part: self.paste_part,
            wait_until_written: taken.is_none(),
            answer: taken.or(self.written),
            held: self.answer_bytes,
        }
    }

    /// A write whose caller waits until the queue takes it, answered through `taken`.
    pub(crate) fn awaiting_take(bytes: Bytes, taken: WriteAnswer) -> Self {
        Self {
            bytes,
            taken: Some(taken),
            written: None,
            answer_bytes: None,
            signal_key: None,
            paste_part: None,
        }
    }

    /// A write whose caller waits until its last byte is written, answered through `written`.
    pub(crate) fn awaiting_written(bytes: Bytes, written: WriteAnswer) -> Self {
        Self {
            bytes,
            taken: None,
            written: Some(written),
            answer_bytes: None,
            signal_key: None,
            paste_part: None,
        }
    }

    /// An answer to the program, whose bytes count against the answers' bound until written.
    pub(crate) fn answer(bytes: Bytes, answer_bytes: AnswerBytes) -> Self {
        Self {
            bytes,
            taken: None,
            written: None,
            answer_bytes: Some(answer_bytes),
            signal_key: None,
            paste_part: None,
        }
    }

    /// The one-byte write `key` in its place in line, which `claim` answers: written there unless
    /// the read loop sends it as its signal first.
    pub(crate) fn signal_key(key: u8, claim: Arc<SignalKeyClaim>) -> Self {
        Self {
            bytes: Bytes::from(vec![key]),
            taken: None,
            written: None,
            answer_bytes: None,
            signal_key: Some(claim),
            paste_part: None,
        }
    }

    /// A write carrying `part` of a paste, whose caller waits until the queue takes it, answered
    /// through `taken`; an interrupt key may cut it while it waits.
    pub(crate) fn paste_part(bytes: Bytes, part: PastePart, taken: WriteAnswer) -> Self {
        Self {
            bytes,
            taken: Some(taken),
            written: None,
            answer_bytes: None,
            signal_key: None,
            paste_part: Some(part),
        }
    }
}

impl SignalKeyClaim {
    /// A claim whose take is answered through `taken`.
    pub(crate) fn new(taken: WriteAnswer) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SignalKeyState::Unwritten {
                taken: Some(taken),
                may_signal: true,
            }),
        })
    }

    /// Sends the key as its signal through `send` while it is not yet written, answering its take
    /// unless the queue already took it. A key `send` does not turn into a signal stays in line,
    /// and so does one whose signal failed, logged and never tried again.
    pub(crate) fn send_as_signal(&self, send: impl FnOnce() -> io::Result<bool>) {
        let mut state = self.lock_state();
        let SignalKeyState::Unwritten { taken, may_signal } = &mut *state else {
            return;
        };
        if !*may_signal {
            return;
        }
        match send() {
            Ok(false) => {}
            Ok(true) => {
                if let Some(taken) = taken.take() {
                    answer_write(taken, Ok(()));
                }
                *state = SignalKeyState::Signaled;
            }
            Err(error) => {
                *may_signal = false;
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a key could not be sent as its signal, so it is written in line"
                );
            }
        }
    }

    /// Whether the key was written or went as its signal, so nothing more is decided for it.
    pub(crate) fn is_settled(&self) -> bool {
        !matches!(*self.lock_state(), SignalKeyState::Unwritten { .. })
    }

    /// The queue taking the key in its place in line.
    fn take_in_line(&self) -> KeyInLine {
        match &mut *self.lock_state() {
            SignalKeyState::Unwritten { taken, .. } => KeyInLine::Waiting(taken.take()),
            SignalKeyState::Signaled | SignalKeyState::Written | SignalKeyState::Refused => {
                KeyInLine::Settled
            }
        }
    }

    fn is_signaled(&self) -> bool {
        matches!(*self.lock_state(), SignalKeyState::Signaled)
    }

    fn mark_written(&self) {
        *self.lock_state() = SignalKeyState::Written;
    }

    /// Settles a key the queue drops unwritten, unless it already went as its signal.
    fn mark_refused(&self) {
        let mut state = self.lock_state();
        if matches!(*state, SignalKeyState::Unwritten { .. }) {
            *state = SignalKeyState::Refused;
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, SignalKeyState> {
        self.state
            .lock()
            .expect("no panic holds a key's claim, since a panic ends the daemon")
    }
}

impl WriteStop {
    fn error(self) -> TerminalWriteError {
        match self {
            Self::Closed => TerminalWriteError::Closed,
            Self::Ended => TerminalWriteError::Ended,
        }
    }
}

/// Sends a write's answer; a writer that stopped waiting has dropped its receiver, which is not an
/// error.
pub(crate) fn answer_write(answer: WriteAnswer, result: Result<(), TerminalWriteError>) {
    if answer.send(result).is_err() {
        tracing::debug!("a terminal write's answer had no reader: its writer stopped waiting");
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use bytes::Bytes;
    use tokio::sync::mpsc;
    use tokio::sync::oneshot::{self, error::TryRecvError};

    use super::{
        PastePart, QueuedWrite, SignalKeyClaim, TerminalWriteError, WRITE_QUEUE_BYTES, WriteIntake,
        WriteQueue,
    };

    /// What a write's caller receives.
    pub(crate) type Answer = oneshot::Receiver<Result<(), TerminalWriteError>>;

    fn push(queue: &mut WriteQueue, bytes: &'static [u8]) -> Answer {
        let (answer, receiver) = oneshot::channel();
        queue.push(QueuedWrite::awaiting_written(
            Bytes::from_static(bytes),
            answer,
        ));
        receiver
    }

    /// Hands `bytes` to the intake as a write whose caller waits for its take.
    pub(crate) fn hand_over(intake: &WriteIntake, bytes: Bytes) -> Answer {
        let (taken, receiver) = oneshot::channel();
        assert!(
            intake
                .send(QueuedWrite::awaiting_take(bytes, taken))
                .is_ok(),
            "the intake is open"
        );
        receiver
    }

    #[test]
    fn a_signal_key_cuts_the_paste_ahead_of_it_and_writes_its_end_mark_first() {
        let mut queue = WriteQueue::new();
        let (intake, mut receiver) = mpsc::unbounded_channel();
        let (taken, _first_taken) = oneshot::channel();
        queue.push(QueuedWrite::paste_part(
            Bytes::from_static(b"\x1b[200~ab"),
            PastePart {
                is_first: true,
                is_bracketed: true,
            },
            taken,
        ));
        // The paste's first write is in flight, one byte of it left.
        queue.advance(7);
        let (taken, _rest_taken) = oneshot::channel();
        let rest = QueuedWrite::paste_part(
            Bytes::from_static(b"rm -rf ~\n\x1b[201~"),
            PastePart {
                is_first: false,
                is_bracketed: true,
            },
            taken,
        );
        assert!(intake.send(rest).is_ok(), "the intake is open");
        let (taken, _key_taken) = oneshot::channel();
        let claim = SignalKeyClaim::new(taken);
        let key = QueuedWrite::signal_key(0x03, Arc::clone(&claim));
        assert!(intake.send(key).is_ok(), "the intake is open");

        queue.take_through(&claim, &mut receiver);
        assert!(queue.has_paste_write_before(&claim));
        queue.cut_paste_before(&claim);

        assert_eq!(write_all(&mut queue), b"b\x1b[201~\x03");
    }

    /// Writes every byte the queue holds, in order, as the terminal would.
    pub(crate) fn write_all(queue: &mut WriteQueue) -> Vec<u8> {
        let mut written = Vec::new();
        while let Some(pending) = queue.pending_bytes() {
            written.extend_from_slice(pending);
            let count = pending.len();
            queue.advance(count);
        }
        written
    }

    fn is_waiting(receiver: &mut Answer) -> bool {
        matches!(receiver.try_recv(), Err(TryRecvError::Empty))
    }

    pub(crate) fn is_written(receiver: &mut Answer) -> bool {
        matches!(receiver.try_recv(), Ok(Ok(())))
    }

    fn is_closed(error: &TerminalWriteError) -> bool {
        matches!(error, TerminalWriteError::Closed)
    }

    fn is_ended(error: &TerminalWriteError) -> bool {
        matches!(error, TerminalWriteError::Ended)
    }

    type Stop = (fn(&mut WriteQueue), fn(&TerminalWriteError) -> bool);

    #[test]
    fn writes_go_in_order_and_never_after_the_terminal_stops() {
        assert_queued_writes(None);
        assert_queued_writes(Some((WriteQueue::close, is_closed)));
        assert_queued_writes(Some((WriteQueue::end, is_ended)));
    }

    fn assert_queued_writes(stop: Option<Stop>) {
        let mut queue = WriteQueue::new();
        let mut first = push(&mut queue, b"abcd");
        let mut second = push(&mut queue, b"ef");

        queue.advance(2);
        assert!(is_waiting(&mut first));
        assert!(is_waiting(&mut second));
        assert_eq!(queue.pending_bytes(), Some(&b"cd"[..]));

        if let Some((stop, is_refusal)) = stop {
            stop(&mut queue);
            for receiver in [&mut first, &mut second] {
                assert!(matches!(receiver.try_recv(), Ok(Err(error)) if is_refusal(&error)));
            }
            assert_eq!(queue.pending_bytes(), None);
            let mut later = push(&mut queue, b"gh");
            assert!(matches!(later.try_recv(), Ok(Err(error)) if is_refusal(&error)));
            assert_eq!(queue.pending_bytes(), None);
        } else {
            queue.advance(2);
            assert!(is_written(&mut first));
            assert!(is_waiting(&mut second));
            assert_eq!(queue.pending_bytes(), Some(&b"ef"[..]));
            queue.advance(2);
            assert!(is_written(&mut second));
            assert_eq!(queue.pending_bytes(), None);
        }
    }

    #[test]
    fn a_write_is_answered_once_the_queue_takes_it_and_waits_while_the_queue_is_full() {
        let (intake, mut receiver) = mpsc::unbounded_channel();
        let mut queue = WriteQueue::new();
        let half = Bytes::from(vec![b'a'; WRITE_QUEUE_BYTES / 2]);

        // A program that never reads: nothing is written, yet the writes the queue has room for
        // are answered.
        let mut first = hand_over(&intake, half.clone());
        let mut second = hand_over(&intake, half.clone());
        let mut third = hand_over(&intake, half);
        queue.take_from(&mut receiver);
        assert!(is_written(&mut first));
        assert!(is_written(&mut second));
        assert!(
            is_waiting(&mut third),
            "a write past the bound waits for room"
        );

        // The program reads: the queue drains and the waiting write is taken.
        queue.advance(WRITE_QUEUE_BYTES / 2);
        queue.take_from(&mut receiver);
        assert!(is_written(&mut third));
    }

    #[test]
    fn a_signal_key_goes_as_its_signal_until_it_is_written_and_never_both() {
        let (intake, mut receiver) = mpsc::unbounded_channel();
        let mut queue = WriteQueue::new();

        // A key taken into the queue and signaled before its turn is answered once, never written.
        let _first = hand_over(&intake, Bytes::from_static(b"a"));
        let (taken, mut key) = oneshot::channel();
        let claim = SignalKeyClaim::new(taken);
        assert!(
            intake
                .send(QueuedWrite::signal_key(b'x', Arc::clone(&claim)))
                .is_ok()
        );
        let _last = hand_over(&intake, Bytes::from_static(b"b"));
        claim.send_as_signal(|| Ok(false));
        queue.take_from(&mut receiver);
        assert!(is_written(&mut key), "the queue's take answers the key");
        claim.send_as_signal(|| Ok(true));
        queue.drop_signaled_keys();
        assert_eq!(write_all(&mut queue), b"ab");

        // A key written in line is never sent as its signal afterwards.
        let (taken, _key) = oneshot::channel();
        let claim = SignalKeyClaim::new(taken);
        assert!(
            intake
                .send(QueuedWrite::signal_key(b'y', Arc::clone(&claim)))
                .is_ok()
        );
        queue.take_from(&mut receiver);
        assert_eq!(write_all(&mut queue), b"y");
        let mut is_sent = false;
        claim.send_as_signal(|| {
            is_sent = true;
            Ok(true)
        });
        assert!(!is_sent && claim.is_settled());

        // A key a failed write drains from the queue is never sent as its signal afterwards.
        let _blocked = hand_over(&intake, Bytes::from_static(b"c"));
        let (taken, _key) = oneshot::channel();
        let claim = SignalKeyClaim::new(taken);
        assert!(
            intake
                .send(QueuedWrite::signal_key(b'z', Arc::clone(&claim)))
                .is_ok()
        );
        queue.take_from(&mut receiver);
        queue.fail(std::io::Error::other("the terminal refused the write"));
        let mut is_sent = false;
        claim.send_as_signal(|| {
            is_sent = true;
            Ok(true)
        });
        assert!(!is_sent && claim.is_settled());
    }
}
