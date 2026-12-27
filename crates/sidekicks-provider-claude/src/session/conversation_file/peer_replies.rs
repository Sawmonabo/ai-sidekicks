//! The receiver's transcript shows when a terminal Claude Code session takes a message.
//! A message that starts a turn gets its answer once the transcript and idle notice agree.
//! A message that joins a turn gets nothing more. An idle notice with no record means the
//! message was not delivered. One watch per transcript follows its appends while a message is awaited
//! in it, or waits for it to appear in any project folder of the config folder's `projects` folder,
//! through the shared file watch over that folder and each project folder in it, rooted at the
//! config folder where `projects` is yet to be made; where none runs, the transcript is read once
//! at the notice.

use std::collections::HashMap;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::FileAppendWatch;
use sidekicks_platforms::wsl::WslSender;
use sidekicks_provider::driver::session_messages::{TerminalTurn, conversation_reference};
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_workspace::file_watch::{
    FileWatch, FileWatchError, FileWatchNotice, WalkFilter, WatchedRoot,
};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tokio_util::either::Either;

use self::fold::{AwaitedMessage, take_transcript_lines};
use crate::inbox::distribution::GuestTerminal;
use crate::live_sessions::ClaudeLiveSession;
use crate::session::conversation_file::find_claude_conversation_file;
use crate::session::conversation_file::lines::ConversationLines;

pub(crate) mod distribution;
mod fold;

pub(crate) use fold::{TerminalReply, read_terminal_turn};

/// The size of each chunk a read of the transcript at a notice takes, so a long transcript is read
/// in bounded pieces.
const NOTICE_READ_LIMIT: usize = 64 * 1024;

/// The messages awaited in terminal sessions' transcripts, each until its receiver's idle notice.
pub(crate) struct ClaudePeerReplies {
    readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>,
    awaited: Mutex<AwaitedReplies>,
    // The waits a send handed back to be kept until their idle notice, by notice id.
    kept: Mutex<HashMap<String, ClaudePeerReplyWait>>,
    // Wait calls rearmed after a restart await an idle notice without sending a message.
    idle: Mutex<HashMap<String, oneshot::Sender<()>>>,
}

#[derive(Default)]
struct AwaitedReplies {
    transcripts: HashMap<TranscriptKey, AwaitedTranscript>,
    // Each awaited notice's transcript and message.
    notices: HashMap<String, (TranscriptKey, String)>,
}

// One transcript: the config folder it is kept under, and its session's id, which names it.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct TranscriptKey {
    place: Option<WslPlace>,
    config_folder: PathBuf,
    session_id: String,
}

// The messages awaited in one transcript with their ids, in the order they were awaited, and the
// way to ask its watch to drain, dropped with the last message, which ends the watch.
struct AwaitedTranscript {
    guest: Option<GuestTerminal>,
    messages: Vec<(String, AwaitedMessage)>,
    drains: Option<mpsc::Sender<oneshot::Sender<()>>>,
}

/// One message's wait for its reply; dropping it stops awaiting the message, as its owner settled
/// the send another way or the idle notice's subscription lapsed, and ends the transcript's watch
/// with its last message.
pub(crate) struct ClaudePeerReplyWait {
    replies: Weak<ClaudePeerReplies>,
    notice_id: String,
}

// Where a watch starts: the transcript, or the config folder's `projects` folder, in any project
// folder of which the transcript is yet to appear, and which may be yet to be made too.
enum TranscriptSource {
    File(PathBuf),
    Folder(PathBuf),
}

// How a wait for the transcript to appear ended: it came, at `path`, with the drain asked as a
// look found it, or no message is awaited in the transcript any more.
enum Arrival {
    Arrived {
        path: PathBuf,
        drained: Option<oneshot::Sender<()>>,
    },
    Unawaited,
}

impl ClaudePeerReplies {
    /// Publishes what each transcript tells to `readings`, read at each reading; a reading made
    /// before a publisher is registered is dropped.
    pub(crate) fn new(
        readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>>,
    ) -> Self {
        Self {
            readings,
            awaited: Mutex::default(),
            kept: Mutex::default(),
            idle: Mutex::default(),
        }
    }

    /// Subscribes before a terminal is asked for its idle notice. Dropping the guard cancels it.
    pub(crate) fn listen_for_idle(
        self: &Arc<Self>,
        notice_id: String,
    ) -> (ClaudePeerReplyWait, oneshot::Receiver<()>) {
        let (sender, receiver) = oneshot::channel();
        lock(&self.idle).insert(notice_id.clone(), sender);
        (
            ClaudePeerReplyWait {
                replies: Arc::downgrade(self),
                notice_id,
            },
            receiver,
        )
    }

    /// Stops watching a terminal transcript once the message was refused.
    pub(crate) fn refused(&self, message_id: &str) {
        let notice_id = lock(&self.awaited)
            .notices
            .iter()
            .find_map(|(notice, (_, id))| (id == message_id).then(|| notice.clone()));
        if let Some(notice_id) = notice_id {
            self.forget(&notice_id);
            let kept = lock(&self.kept).remove(&notice_id);
            drop(kept);
        }
    }

    /// Ends outstanding idle subscriptions and transcript watches on driver shutdown.
    pub(crate) fn release_all(&self) {
        lock(&self.idle).clear();
        let kept = std::mem::take(&mut *lock(&self.kept));
        drop(kept);
    }

    /// Keeps `wait` until its idle notice settles it, for a send whose reply nothing else awaits.
    pub(crate) fn keep_until_idle(&self, wait: ClaudePeerReplyWait) {
        // A fast terminal can answer before the socket write returns.
        let awaited = lock(&self.awaited);
        if awaited.notices.contains_key(&wait.notice_id) {
            lock(&self.kept).insert(wait.notice_id.clone(), wait);
        }
    }

    /// Awaits the reply to message `message_id`, which the daemon is about to send `receiver` and
    /// whose idle notice is `notice_id`, so call it before the message is written. Fails with
    /// `InvalidInput` where the receiver's registry file names no session id or sits in no config
    /// folder, and as the transcript cannot be searched for or measured.
    pub(crate) async fn await_reply(
        self: &Arc<Self>,
        receiver: &ClaudeLiveSession,
        guest: Option<&GuestTerminal>,
        message_id: String,
        notice_id: String,
    ) -> io::Result<ClaudePeerReplyWait> {
        let session_id = receiver.session_id.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the receiver's registry file names no session id",
            )
        })?;
        let config_folder = receiver
            .registry_file
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the receiver's registry file sits in no config folder",
                )
            })?
            .to_path_buf();
        let key = TranscriptKey {
            place: guest.map(|guest| guest.home.place.clone()),
            config_folder,
            session_id,
        };
        let (start_offset, source) = if let Some(guest) = guest {
            let offset = distribution::measure(guest, &key.config_folder, &key.session_id)
                .await?
                .unwrap_or(0);
            (offset, Either::Right(guest.clone()))
        } else if let Some(file) =
            find_claude_conversation_file(&key.config_folder, &key.session_id).await?
        {
            (
                tokio::fs::metadata(&file).await?.len(),
                Either::Left(TranscriptSource::File(file)),
            )
        } else {
            (
                0,
                Either::Left(TranscriptSource::Folder(key.config_folder.join("projects"))),
            )
        };
        let mut awaited = lock(&self.awaited);
        let transcript =
            awaited
                .transcripts
                .entry(key.clone())
                .or_insert_with(|| AwaitedTranscript {
                    guest: guest.cloned(),
                    messages: Vec::new(),
                    drains: None,
                });
        if transcript.guest.as_ref().map(|guest| &guest.home) != guest.map(|guest| &guest.home) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        transcript
            .messages
            .push((message_id.clone(), AwaitedMessage::new(start_offset)));
        if transcript
            .drains
            .as_ref()
            .is_none_or(mpsc::Sender::is_closed)
        {
            // The new watch reads every message's lines again from the lowest start, the bytes
            // before it never read.
            let mut watch_start = start_offset;
            for (_, message) in &mut transcript.messages {
                message.reread();
                watch_start = watch_start.min(message.start_offset);
            }
            let (drains, drain_requests) = mpsc::channel(1);
            tokio::spawn(watch_transcript(
                Arc::downgrade(self),
                key.clone(),
                source,
                watch_start,
                drain_requests,
            ));
            transcript.drains = Some(drains);
        }
        awaited.notices.insert(notice_id.clone(), (key, message_id));
        Ok(ClaudePeerReplyWait {
            replies: Arc::downgrade(self),
            notice_id,
        })
    }

    /// Drains the transcript at idle. A delivered opening can precede its answer on disk,
    /// so its watch continues until the reply arrives or the conversation advances.
    /// Returns `false` where no wait awaits the notice.
    pub(crate) async fn take_idle_notice(&self, orig_msg_id: &str) -> bool {
        if let Some(sender) = lock(&self.idle).remove(orig_msg_id) {
            let _no_longer_waiting = sender.send(());
            return true;
        }
        let found = {
            let awaited = lock(&self.awaited);
            awaited.notices.get(orig_msg_id).map(|(key, message_id)| {
                let transcript = awaited.transcripts.get(key);
                let drains = transcript.and_then(|transcript| transcript.drains.clone());
                let guest = transcript.and_then(|transcript| transcript.guest.clone());
                (key.clone(), message_id.clone(), drains, guest)
            })
        };
        let Some((key, message_id, drains, guest)) = found else {
            return false;
        };
        let complete =
            drain_watch(drains).await || self.read_once(&key, &message_id, guest.as_ref()).await;
        let settled = {
            let mut awaited = lock(&self.awaited);
            if complete
                && let Some(transcript) = awaited.transcripts.get_mut(&key)
                && transcript
                    .drains
                    .as_ref()
                    .is_some_and(|drains| !drains.is_closed())
                && let Some((_, message)) = transcript
                    .messages
                    .iter_mut()
                    .find(|(id, _)| id == &message_id)
                && message.defer_idle(orig_msg_id)
            {
                return true;
            }
            awaited.notices.remove(orig_msg_id);
            remove_message(&mut awaited, &key, &message_id)
        };
        // Losing the guest after a write cannot establish that the message went undelivered.
        if complete {
            self.publish(&key, settled.and_then(|message| message.settle(message_id)));
        }
        // Dropped once the notice settled it, so it forgets nothing still awaited.
        let kept = lock(&self.kept).remove(orig_msg_id);
        drop(kept);
        true
    }

    // Reads the transcript once from the message's start offset into the message, for a message
    // no watch follows; a failed read is logged, and what it read before failing stands.
    async fn read_once(
        &self,
        key: &TranscriptKey,
        message_id: &str,
        guest: Option<&GuestTerminal>,
    ) -> bool {
        let start_offset = self.with_message(key, message_id, |message| {
            message.reread();
            message.start_offset
        });
        let Some(start_offset) = start_offset else {
            return false;
        };
        if let Err(error) = self
            .read_transcript(key, message_id, start_offset, guest)
            .await
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a terminal session's transcript could not be read at its idle notice",
            );
            return false;
        }
        true
    }

    // Folds the transcript from `start_offset` into the message, chunk by chunk; a transcript not
    // there reads as empty.
    async fn read_transcript(
        &self,
        key: &TranscriptKey,
        message_id: &str,
        start_offset: u64,
        guest: Option<&GuestTerminal>,
    ) -> io::Result<()> {
        let (mut reader, source) = if let Some(guest) = guest {
            (
                Either::Right(distribution::read(guest, key, start_offset).await?),
                key.config_folder.clone(),
            )
        } else {
            let Some(file) =
                find_claude_conversation_file(&key.config_folder, &key.session_id).await?
            else {
                return Ok(());
            };
            (Either::Left(open_at(&file, start_offset).await?), file)
        };
        let mut lines = ConversationLines::new(&source, start_offset);
        let mut buffer = vec![0_u8; NOTICE_READ_LIMIT];
        loop {
            let part;
            let chunk = match &mut reader {
                Either::Left(reader) => {
                    let count = reader.read(&mut buffer).await?;
                    &buffer[..count]
                }
                Either::Right(stream) => {
                    part = stream.read_bytes_reply().await?;
                    part.as_ref()
                }
            };
            if chunk.is_empty() {
                return Ok(());
            }
            let read = take_transcript_lines(&mut lines, chunk, start_offset);
            let delivered = self.with_message(key, message_id, |message| {
                read.iter()
                    .filter_map(|line| message.fold(message_id, line))
                    .collect::<Vec<_>>()
            });
            self.publish(key, delivered.into_iter().flatten());
        }
    }

    // Runs `visit` on the awaited message, `None` where it is no longer awaited.
    fn with_message<T>(
        &self,
        key: &TranscriptKey,
        message_id: &str,
        visit: impl FnOnce(&mut AwaitedMessage) -> T,
    ) -> Option<T> {
        lock(&self.awaited)
            .transcripts
            .get_mut(key)
            .and_then(|transcript| {
                transcript
                    .messages
                    .iter_mut()
                    .find(|(awaited_id, _)| awaited_id == message_id)
            })
            .map(|(_, message)| visit(message))
    }

    // The lowest start offset of the messages awaited in the transcript, past every byte where
    // none is.
    fn lowest_start(&self, key: &TranscriptKey) -> u64 {
        lock(&self.awaited)
            .transcripts
            .get(key)
            .and_then(|transcript| {
                transcript
                    .messages
                    .iter()
                    .map(|(_, message)| message.start_offset)
                    .min()
            })
            .unwrap_or(u64::MAX)
    }

    // Publishes each reading, read from the registration at the call.
    fn publish(
        &self,
        key: &TranscriptKey,
        readings: impl IntoIterator<Item = SessionMessageReading>,
    ) {
        if let Some(publisher) = self.readings.port() {
            for mut reading in readings {
                if let SessionMessageReading::Delivered {
                    turn_record: Some(turn),
                    ..
                }
                | SessionMessageReading::Answered {
                    turn_record: turn, ..
                }
                | SessionMessageReading::Failed {
                    turn_record: turn, ..
                } = &mut reading
                {
                    let provider = crate::DESCRIPTOR.provider_id();
                    let reference = conversation_reference(
                        &provider,
                        key.place.as_ref(),
                        &key.config_folder,
                        &key.session_id,
                    );
                    *turn = TerminalTurn::record(provider, reference, &key.session_id, turn);
                }
                publisher.publish(reading);
            }
        }
    }

    // Stops awaiting the notice's message.
    fn forget(&self, notice_id: &str) {
        lock(&self.idle).remove(notice_id);
        let mut awaited = lock(&self.awaited);
        if let Some((key, message_id)) = awaited.notices.remove(notice_id) {
            remove_message(&mut awaited, &key, &message_id);
        }
    }
}

impl Drop for ClaudePeerReplyWait {
    fn drop(&mut self) {
        if let Some(replies) = self.replies.upgrade() {
            replies.forget(&self.notice_id);
        }
    }
}

// Removes the message from its transcript, and the transcript, its watch's drains with it, once
// no message is awaited in it.
fn remove_message(
    awaited: &mut AwaitedReplies,
    key: &TranscriptKey,
    message_id: &str,
) -> Option<AwaitedMessage> {
    let transcript = awaited.transcripts.get_mut(key)?;
    let position = transcript
        .messages
        .iter()
        .position(|(awaited_id, _)| awaited_id == message_id);
    let message = position.map(|position| transcript.messages.remove(position).1);
    if transcript.messages.is_empty() {
        awaited.transcripts.remove(key);
    }
    message
}

async fn open_at(file: &Path, start: u64) -> io::Result<tokio::fs::File> {
    let mut reader = tokio::fs::File::open(file).await?;
    reader.seek(SeekFrom::Start(start)).await?;
    Ok(reader)
}

// Asks the transcript's watch to fold everything appended so far; `false` where no watch runs or
// it ended before answering.
async fn drain_watch(drains: Option<mpsc::Sender<oneshot::Sender<()>>>) -> bool {
    let Some(drains) = drains else {
        return false;
    };
    let (drained, answer) = oneshot::channel();
    drains.send(drained).await.is_ok() && answer.await.is_ok()
}

/// One restart reading needs only the next append, or the arrival of a missing
/// transcript. Reopen the exact route through the same local and guest watches.
pub(crate) async fn next_append(
    folder: PathBuf,
    session: String,
    guest: Option<GuestTerminal>,
    start: u64,
) -> io::Result<()> {
    let key = TranscriptKey {
        place: guest.as_ref().map(|guest| guest.home.place.clone()),
        config_folder: folder,
        session_id: session,
    };
    if let Some(guest) = guest {
        let mut stream = distribution::watch(&guest, &key, start).await?;
        let _length = stream.read_reply::<usize>().await?;
        return Ok(());
    }
    let path = if let Some(path) =
        find_claude_conversation_file(&key.config_folder, &key.session_id).await?
    {
        path
    } else {
        let (_keep, mut drains) = mpsc::channel(1);
        let Arrival::Arrived { path, .. } =
            await_transcript(&key, &key.config_folder.join("projects"), &mut drains).await?
        else {
            return Err(io::ErrorKind::Interrupted.into());
        };
        path
    };
    FileAppendWatch::watch_from(&path, start)
        .await?
        .next_appended()
        .await?;
    Ok(())
}

// A missing transcript or config folder can be read again at idle. Report other watch failures
// before falling back to that same read.
async fn watch_transcript(
    replies: Weak<ClaudePeerReplies>,
    key: TranscriptKey,
    source: Either<TranscriptSource, GuestTerminal>,
    start: u64,
    mut drain_requests: mpsc::Receiver<oneshot::Sender<()>>,
) {
    let result = match source {
        Either::Right(guest) => {
            distribution::follow(&guest, &replies, &key, start, &mut drain_requests).await
        }
        Either::Left(source) => {
            follow_local(
                &key,
                source,
                start,
                &mut drain_requests,
                Either::Left(replies),
            )
            .await
        }
    };
    if let Err(error) = result
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            session_id = %key.session_id,
            error = &error as &(dyn Error + 'static),
            "a terminal session's transcript watch failed, so its messages are read at their \
             notices",
        );
    }
}

// Folds each chunk appended to the transcript from byte `start`, waiting for it to appear first
// where it is not there yet, and at each drain asked folds everything appended so far before
// answering. Ends once no message is awaited in it; fails as a folder or the file cannot be
// watched or read.
async fn follow_local(
    key: &TranscriptKey,
    source: TranscriptSource,
    start: u64,
    drain_requests: &mut mpsc::Receiver<oneshot::Sender<()>>,
    mut destination: Either<Weak<ClaudePeerReplies>, WslSender>,
) -> io::Result<()> {
    let (file, mut pending) = match source {
        TranscriptSource::File(file) => (file, None),
        TranscriptSource::Folder(projects) => {
            let arrival = await_transcript(key, &projects, drain_requests).await?;
            match arrival {
                Arrival::Arrived { path, drained } => (path, drained),
                Arrival::Unawaited => return Ok(()),
            }
        }
    };
    let mut watch = FileAppendWatch::watch_from(&file, start).await?;
    let mut lines = ConversationLines::new(&file, start);
    let mut push = async |chunk: &[u8]| match &mut destination {
        Either::Left(replies) => {
            Ok::<_, io::Error>(chunk.is_empty() || fold_chunk(replies, key, &mut lines, chunk))
        }
        Either::Right(output) => {
            output.reply(&chunk.len()).await?;
            output.write_all(chunk).await?;
            Ok(true)
        }
    };
    loop {
        let drained = if let Some(drained) = pending.take() {
            drained
        } else {
            tokio::select! {
                request = drain_requests.recv() => match request {
                    Some(drained) => drained,
                    None => return Ok(()),
                },
                appended = watch.next_appended() => {
                    if !push(&appended?).await? {
                        return Ok(());
                    }
                    continue;
                }
            }
        };
        loop {
            let chunk = watch.drain().await?;
            // The empty chunk marks a completed drain, also on a guest stream.
            if !push(&chunk).await? {
                return Ok(());
            }
            if chunk.is_empty() {
                break;
            }
        }
        // A notice that stopped waiting needs no answer.
        let _unheard = drained.send(());
    }
}

// Waits for the transcript to appear in any project folder of `projects`, the config folder's
// `projects` folder, through one watch over that folder and each project folder in it, which
// watches a project folder made meanwhile and looks in it at once; where `projects` is yet to be
// made, the watch is rooted at the config folder and covers only `projects` inside it, so one made
// in place is watched and looked in the same way. The transcript is looked for once the watch is
// set, as it may have come since the last look, and at each drain asked, as a change the watch has
// yet to tell would otherwise wait for the notice; a drain asked while it is still missing is
// dropped unanswered, so the notice reads the transcript once itself. Fails as the root cannot be
// watched or listed, a root not found failing with its resolve's kind, or the watch fails.
async fn await_transcript(
    key: &TranscriptKey,
    projects: &Path,
    drain_requests: &mut mpsc::Receiver<oneshot::Sender<()>>,
) -> io::Result<Arrival> {
    let file_name = format!("{}.jsonl", key.session_id);
    let (root, projects_name) = if tokio::fs::try_exists(projects).await? {
        (projects, None)
    } else {
        (key.config_folder.as_path(), projects.file_name())
    };
    let root = WatchedRoot {
        path: root.to_path_buf(),
        filter: transcript_filter(projects_name.map(OsStr::to_os_string), file_name.clone()),
    };
    let (mut watch, _) = <FileWatch>::start(vec![root]).await.map_err(|error| {
        let kind = if let FileWatchError::RootUnresolved { source, .. } = &error {
            source.kind()
        } else {
            io::ErrorKind::Other
        };
        io::Error::new(kind, error)
    })?;
    if let Some(path) = find_claude_conversation_file(&key.config_folder, &key.session_id).await? {
        return Ok(Arrival::Arrived {
            path,
            drained: None,
        });
    }
    loop {
        tokio::select! {
            request = drain_requests.recv() => {
                let Some(drained) = request else {
                    return Ok(Arrival::Unawaited);
                };
                if let Some(path) =
                    find_claude_conversation_file(&key.config_folder, &key.session_id).await?
                {
                    return Ok(Arrival::Arrived { path, drained: Some(drained) });
                }
                drop(drained);
            }
            notice = watch.next_notice() => match notice {
                // The watch names the transcript by its real path; the search names it as the
                // notice's read does.
                Some(FileWatchNotice::Changed(paths)) => {
                    if paths.iter().any(|path| path.file_name() == Some(OsStr::new(&file_name)))
                        && let Some(path) =
                            find_claude_conversation_file(&key.config_folder, &key.session_id)
                                .await?
                    {
                        return Ok(Arrival::Arrived { path, drained: None });
                    }
                }
                // The watch logged each folder the system's ceiling left unwatched, which each
                // drain's search still looks in.
                Some(FileWatchNotice::Incomplete) => {}
                Some(FileWatchNotice::Failed(error)) => return Err(io::Error::other(error)),
                None => return Err(io::Error::other("the project folders' watch ended")),
            },
        }
    }
}

// What the transcript's watch covers, each path read from its root: every project folder, and
// inside one only the transcript `file_name`, so a session's own folder beside its transcript takes
// no watch. Where the root is the config folder, `projects_name` names its `projects` folder, the
// one entry of the root covered.
fn transcript_filter(projects_name: Option<OsString>, file_name: String) -> WalkFilter {
    WalkFilter::new(move |relative_path: &Path| {
        let mut components = relative_path.components();
        if let Some(projects_name) = &projects_name
            && components
                .next()
                .is_some_and(|first| first.as_os_str() != projects_name.as_os_str())
        {
            return false;
        }
        let in_projects = components.as_path();
        let depth = in_projects.components().count();
        depth < 2 || (depth == 2 && in_projects.file_name() == Some(OsStr::new(&file_name)))
    })
}

// Publish deliveries and any answers whose idle notices beat the transcript to disk.
// Return `false` once the replies are gone.
fn fold_chunk(
    replies: &Weak<ClaudePeerReplies>,
    key: &TranscriptKey,
    lines: &mut ConversationLines,
    chunk: &[u8],
) -> bool {
    let Some(replies) = replies.upgrade() else {
        return false;
    };
    let read = take_transcript_lines(lines, chunk, replies.lowest_start(key));
    if read.is_empty() {
        return true;
    }
    let mut settled = Vec::new();
    let delivered: Vec<SessionMessageReading> = {
        let mut awaited = lock(&replies.awaited);
        let Some(transcript) = awaited.transcripts.get_mut(key) else {
            return true;
        };
        let mut delivered = Vec::new();
        for line in &read {
            for (message_id, message) in &mut transcript.messages {
                delivered.extend(message.fold(message_id, line));
            }
        }
        // Fold the whole append before collecting an answer split over several blocks.
        if chunk.ends_with(b"\n") {
            for (message_id, message) in &mut transcript.messages {
                if let Some(notice) = message.ready_notice() {
                    settled.push((notice, message_id.clone()));
                }
            }
        }
        for (notice, id) in &settled {
            awaited.notices.remove(notice);
            if let Some(message) = remove_message(&mut awaited, key, id) {
                delivered.extend(message.settle(id.clone()));
            }
        }
        delivered
    };
    replies.publish(key, delivered);
    for (notice, _) in settled {
        let kept = lock(&replies.kept).remove(&notice);
        drop(kept);
    }
    true
}

#[cfg(test)]
mod tests;
