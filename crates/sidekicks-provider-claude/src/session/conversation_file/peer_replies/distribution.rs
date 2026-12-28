//! Follow the same transcript on the guest's disk. One stream carries bounded appends
//! and each drain's acknowledgement in order. Closing it ends the guest's file watch.

use std::io;
use std::sync::Weak;

use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use serde::{Deserialize, Serialize};
use sidekicks_platforms::wsl::WslStream;
use tokio::io::AsyncReadExt as _;
use tokio::sync::{mpsc, oneshot};
use tokio_util::either::Either;

use super::{
    ClaudePeerReplies, ConversationLines, NOTICE_READ_LIMIT, TranscriptKey, TranscriptSource,
    find_claude_conversation_file, fold_chunk, follow_local, open_at,
};
use crate::inbox::distribution::GuestTerminal;
use crate::inbox::guest::TerminalOperation;

/// A lookup or read of this terminal's original transcript through the guest inbox.
#[derive(Serialize, Deserialize)]
pub(crate) struct Request {
    key: TranscriptKey,
    operation: Operation,
}

#[derive(Serialize, Deserialize)]
enum Operation {
    Measure,
    Read(u64),
    Watch(u64),
}

impl Request {
    /// Only the machine that owns the files resolves a transcript path or opens a watch.
    pub(crate) async fn serve(self, mut stream: WslStream) -> io::Result<()> {
        let key = &self.key;
        let file = find_claude_conversation_file(&key.config_folder, &key.session_id).await?;
        match self.operation {
            Operation::Measure => {
                let size = match file {
                    Some(file) => Some(tokio::fs::metadata(file).await?.len()),
                    None => None,
                };
                stream.reply(&size).await
            }
            Operation::Read(start) => {
                if let Some(file) = file {
                    let mut reader = open_at(&file, start).await?;
                    let mut chunk = vec![0; NOTICE_READ_LIMIT];
                    loop {
                        let count = reader.read(&mut chunk).await?;
                        if count == 0 {
                            break;
                        }
                        stream.reply_bytes(&chunk[..count]).await?;
                    }
                }
                stream.reply_bytes(&[]).await
            }
            Operation::Watch(start) => {
                let source = match file {
                    Some(file) => TranscriptSource::File(file),
                    None => TranscriptSource::Folder(key.config_folder.join("projects")),
                };
                serve_watch(stream, key, source, start).await
            }
        }
    }
}

// End the watch when either the host stops sending drains or the local reader exits.
async fn serve_watch(
    stream: WslStream,
    key: &TranscriptKey,
    source: TranscriptSource,
    start: u64,
) -> io::Result<()> {
    let (mut input, output) = stream.split();
    let (send, mut drains) = mpsc::channel(1);
    // The receiver reads one drain at a time. A dropped drain means the
    // transcript is still missing, so the host makes the normal final read.
    let controls = async {
        loop {
            input.read_reply::<()>().await?;
            let (drained, answer) = oneshot::channel();
            if send.send(drained).await.is_err() || answer.await.is_err() {
                return Ok(());
            }
        }
    };
    tokio::select! {
        ended = controls => ended,
        ended = follow_local(key, source, start, &mut drains, Either::Right(output)) => ended,
    }
}

fn operation(key: &TranscriptKey, operation: Operation) -> TerminalOperation {
    TerminalOperation::Transcript(Request {
        key: key.clone(),
        operation,
    })
}

/// Check the original session file before a fork or measure the reply boundary before a write.
pub(crate) async fn measure(
    guest: &GuestTerminal,
    config: &std::path::Path,
    session: &str,
) -> io::Result<Option<u64>> {
    let key = TranscriptKey {
        config_folder: config.to_owned(),
        session_id: session.to_owned(),
        place: Some(guest.home.place.clone()),
    };
    guest.request(operation(&key, Operation::Measure)).await
}

/// Reopen from the original byte when a watch ended before the idle notice.
pub(super) async fn read(
    guest: &GuestTerminal,
    key: &TranscriptKey,
    start: u64,
) -> io::Result<WslStream> {
    guest.open(operation(key, Operation::Read(start))).await
}

/// Follow an existing or future guest transcript from its last measured length.
pub(super) async fn watch(
    guest: &GuestTerminal,
    key: &TranscriptKey,
    start: u64,
) -> io::Result<WslStream> {
    guest.open(operation(key, Operation::Watch(start))).await
}

/// Fold the guest's bounded appends using the sender's existing message and turn ids.
pub(super) async fn follow(
    guest: &GuestTerminal,
    replies: &Weak<ClaudePeerReplies>,
    key: &TranscriptKey,
    start: u64,
    drains: &mut mpsc::Receiver<oneshot::Sender<()>>,
) -> io::Result<()> {
    let mut stream = watch(guest, key, start).await?;
    let mut lines = ConversationLines::new(&key.config_folder, start);
    let mut chunk = vec![0; NOTICE_READ_LIMIT];
    let mut pending: Option<oneshot::Sender<()>> = None;
    let mut deadline = tokio::time::Instant::now();
    loop {
        tokio::select! {
            drain = drains.recv(), if pending.is_none() => {
                let Some(drain) = drain else {return Ok(());};
                pending = Some(drain);
                deadline = tokio::time::Instant::now() + CLAUDE_REQUEST_DEADLINE;
                tokio::time::timeout_at(deadline, stream.reply(&())).await??;
            }
            () = tokio::time::sleep_until(deadline), if pending.is_some() => {
                return Err(io::ErrorKind::TimedOut.into());
            }
            length = stream.read_reply::<usize>() => {
                let length = length?;
                if length == 0 {
                    let drained = pending.take().ok_or(io::ErrorKind::InvalidData)?;
                    let _unheard = drained.send(());
                    continue;
                }
                let bytes = chunk.get_mut(..length).ok_or(io::ErrorKind::InvalidData)?;
                tokio::time::timeout(CLAUDE_REQUEST_DEADLINE,stream.read_exact(bytes)).await??;
                if !fold_chunk(replies,key,&mut lines,bytes) {return Ok(());}
            }
        }
    }
}
