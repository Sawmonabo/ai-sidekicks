//! A session's recording outlives an individual connection. Admission and deduplication
//! happen together, before the next frame on that connection can arrive.

use std::sync::Arc;

use bytes::Bytes;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::voice::{
    VoiceDictationFailure, VoiceDictationFrame, VoiceDictationWriteRequest,
};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::feed::Feed;
use tokio::sync::{mpsc, oneshot, watch};

use super::feed::PictureFeed;
use super::state::VoiceOwner;
use crate::account::observer::ProviderAccountObserver;

/// The live owner's handles and the last picture for a reconnecting reader.
pub struct Recording {
    /// Only this owner can supply audio or subscribe to these words.
    pub owner: VoiceOwner,
    picture: watch::Receiver<Words>,
    audio: Option<mpsc::Sender<Audio>>,
    next: u64,
    stop: watch::Sender<Stop>,
}

/// One admitted audio frame. Taking it releases the writer's credit.
pub struct Audio {
    bytes: Bytes,
    read: oneshot::Sender<()>,
}

impl Audio {
    /// The PCM samples, in the order they reached the daemon.
    pub fn take(self) -> Bytes {
        let _disconnected = self.read.send(());
        self.bytes
    }
}

/// The driver's half of a recording, scoped to the session's account.
pub struct RecordingRequest {
    /// The session whose project supplies speech hints.
    pub session: SessionId,
    /// The account to sign in with.
    pub account: ProviderAccountId,
    /// The session's branch reader for speech hints, including worktrees in another place.
    pub git: sidekicks_workspace::git::process::GitRunner,
    /// The shared reader which owns the account's renewal lock.
    pub observer: Arc<ProviderAccountObserver>,
    /// The person's language pick, if any.
    pub language: Option<String>,
    /// Ordered audio accepted before the stop.
    pub audio: mpsc::Receiver<Audio>,
    /// The last words and the words in progress.
    pub outlet: RecordingOutlet,
    /// A cancellation may supersede a graceful stop.
    pub stop: watch::Receiver<Stop>,
}

/// How a recording should finish.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The source still accepts audio.
    Open,
    /// Settle the words supplied so far.
    Finish(tokio::time::Instant),
    /// Discard the words, including those still arriving.
    Cancel,
}

struct Words {
    session: SessionId,
    committed: String,
    interim: String,
    ended: Option<VoiceDictationFrame>,
}

/// The driver's updates to the recording, shared by all readers.
#[derive(Clone)]
pub struct RecordingOutlet(watch::Sender<Words>);

impl RecordingOutlet {
    /// Replaces the part of the transcript the recognizer is still revising.
    pub fn interim(&self, words: String) {
        self.0.send_modify(|state| state.interim = words);
    }

    /// Settles one phrase.
    pub fn commit(&self) {
        self.0.send_if_modified(|state| {
            if state.interim.is_empty() {
                return false;
            }
            if !state.committed.is_empty() {
                state.committed.push(' ');
            }
            state.committed.push_str(&state.interim);
            state.interim.clear();
            true
        });
    }

    /// Closes with the last settled words, or clears the draft on cancellation.
    pub fn end(&self, failure: Option<VoiceDictationFailure>, canceled: bool) {
        if !canceled {
            self.commit();
        }
        self.0.send_modify(|state| {
            if canceled {
                state.interim.clear();
                state.committed.clear();
            }
            state.ended = Some(VoiceDictationFrame::Ended {
                session_id: state.session,
                failure: if canceled { None } else { failure },
            });
        });
    }
}

impl Recording {
    /// Reserves five seconds of full-sized frames during connection setup.
    pub fn open(
        owner: VoiceOwner,
        session: SessionId,
        account: ProviderAccountId,
        observer: Arc<ProviderAccountObserver>,
        language: Option<String>,
        git: sidekicks_workspace::git::process::GitRunner,
    ) -> (Self, RecordingRequest) {
        let (tx, audio) = mpsc::channel(50);
        let (stop, signals) = watch::channel(Stop::Open);
        let (outlet, picture) = watch::channel(Words {
            session,
            committed: String::new(),
            interim: String::new(),
            ended: None,
        });
        (
            Self {
                owner,
                picture,
                audio: Some(tx),
                next: 0,
                stop,
            },
            RecordingRequest {
                session,
                account,
                observer,
                git,
                language,
                audio,
                outlet: RecordingOutlet(outlet),
                stop: signals,
            },
        )
    }

    /// Accepts a new frame in dispatch order. Acknowledgment waits for the consumer so a
    /// window sending at the receiver's pace cannot exhaust the bounded intake.
    pub fn admit(
        &mut self,
        request: &VoiceDictationWriteRequest,
    ) -> Result<Option<oneshot::Receiver<()>>, HandlerError> {
        let number = request.sequence_number.get();
        let Some(audio) = self.audio.as_ref() else {
            return Ok(None);
        };
        if number < self.next || self.picture.borrow().ended.is_some() {
            return Ok(None);
        }
        let (read, ack) = oneshot::channel();
        match audio.try_send(Audio {
            bytes: request.audio.clone().into_bytes(),
            read,
        }) {
            Ok(()) => {
                self.next = number + 1;
                Ok(Some(ack))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Ok(None),
            Err(mpsc::error::TrySendError::Full(_)) => Err(HandlerError::Internal(
                "the recording's audio intake is full".into(),
            )),
        }
    }

    /// Stops admission and lets the service commit its last words unless canceled.
    pub fn stop(&mut self, cancel: bool) {
        self.stop.send_if_modified(|state| {
            if *state == Stop::Cancel || !cancel && *state != Stop::Open {
                return false;
            }
            *state = if cancel {
                Stop::Cancel
            } else {
                Stop::Finish(tokio::time::Instant::now())
            };
            true
        });
        self.audio = None;
    }

    /// The recording this stop reached. A second start can replace it while a caller waits.
    pub fn settled(&self) -> impl Future<Output = Result<(), HandlerError>> + Send + use<> {
        let mut picture = self.picture.clone();
        async move {
            picture
                .wait_for(|words| words.ended.is_some())
                .await
                .map_err(|error| HandlerError::Internal(error.into()))?;
            Ok(())
        }
    }

    /// Replays the latest full draft before the end, even for a slow subscriber.
    pub fn subscribe(&self) -> impl Feed<Emission = VoiceDictationFrame> + use<> {
        let mut sent = (String::new(), String::new());
        PictureFeed {
            picture: self.picture.clone(),
            ended: false,
            take: move |state: &Words| {
                let session_id = state.session;
                if sent.0 != state.committed || sent.1 != state.interim {
                    sent.0.clone_from(&state.committed);
                    sent.1.clone_from(&state.interim);
                    Some((
                        VoiceDictationFrame::Words {
                            session_id,
                            committed: sent.0.clone(),
                            in_progress: sent.1.clone(),
                        },
                        false,
                    ))
                } else {
                    state.ended.clone().map(|frame| (frame, true))
                }
            },
        }
    }
}
