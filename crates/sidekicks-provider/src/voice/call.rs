//! A call carries one latest picture. The ordered record behind it preserves every settled
//! utterance, including those a slow reader has already missed.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::run::queue::MessageText;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::voice::{
    VoiceCallAgentTranscriptDoneFrame, VoiceCallAgentTranscriptDoneKind, VoiceCallClosedCause,
    VoiceCallClosedFrame, VoiceCallEndedKind, VoiceCallErrorCause, VoiceCallErrorFrame,
    VoiceCallFrame, VoiceCallStartedFrame, VoiceCallStartedKind, VoiceCallStoppedCause,
    VoiceCallStoppedFrame, VoiceCallUserTranscriptDeltaFrame, VoiceCallUserTranscriptDeltaKind,
    VoiceCallUserTranscriptDoneFrame, VoiceCallUserTranscriptDoneKind,
};
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText, TextError, is_blank};
use sidekicks_ipc::stream::feed::Feed;
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use super::feed::PictureFeed;
use super::state::VoiceOwner;

/// The hand-off from the machine holding the call to the provider's conversation.
pub struct CallRequest {
    /// The conversation's session.
    pub session: SessionId,
    /// The window's peer description, passed unmodified.
    pub offer: NonEmptyText,
    /// The native conversation the daemon authorized on the owner's exact account.
    pub conversation: String,
    /// Earlier voice messages, in conversation order.
    pub initial: Vec<Utterance>,
    /// The receiver for frames of this call only.
    pub call: Arc<Call>,
}

/// One item of an earlier spoken exchange.
pub struct Utterance {
    /// True for a reply, false for the person's words.
    pub assistant: bool,
    /// The spoken words.
    pub text: String,
}

/// A completed utterance, either live or read from the provider's history.
pub struct SpokenMessage {
    /// The words heard or spoken.
    pub text: MessageText,
    /// Only a spoken answer carries the provider's segment id.
    pub answer_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
}

impl SpokenMessage {
    /// A blank segment carries no transcript row.
    pub fn new(text: String, answer_id: Option<String>) -> Result<Option<Self>, TextError> {
        if is_blank(&text) {
            return Ok(None);
        }
        Ok(Some(Self {
            text: MessageText::new(text)?,
            answer_id: answer_id.map(FreeFormText::new).transpose()?,
        }))
    }
}

/// The same estimate governs context admission and final answers.
pub fn estimated_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// The session's durable spoken history and time record. Dropping the log releases its sleep hold.
pub trait CallLog: Send + Sync {
    /// Commit the person's message, or the agent's answer with its provider id.
    fn record<'a>(
        &'a self,
        text: &'a str,
        answer_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;
    /// Persist the duration even if the provider could not identify the model.
    fn duration<'a>(
        &'a self,
        model: Option<&'a str>,
        micros_per_minute: Option<u64>,
        duration: Duration,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// Why the stream ended.
pub enum End {
    /// Locally stopped.
    Stopped,
    /// Closed by the service.
    Closed(Option<String>),
    /// The service reported a failure.
    Error(NonEmptyText),
}

#[derive(Default)]
struct Picture {
    started: Option<(Instant, Option<String>, Option<u64>)>,
    heard: String,
    sequence: u64,
    user: Option<(u64, String)>,
    agent: Option<(u64, String)>,
    closed_at: Option<Instant>,
    storage_failed: bool,
    end: Option<VoiceCallFrame>,
}

/// One active call and the latest words it heard and spoke.
pub struct Call {
    /// The window that supplied this peer's offer.
    pub owner: VoiceOwner,
    /// Its session, also the address of the provider's live conversation.
    pub session: SessionId,
    picture: watch::Sender<Picture>,
    log: Mutex<Option<Box<dyn CallLog>>>,
}

impl Call {
    /// Creates the call before the driver sends the offer.
    pub fn new(owner: VoiceOwner, session: SessionId, log: Box<dyn CallLog>) -> Self {
        Self {
            owner,
            session,
            picture: watch::channel(Picture::default()).0,
            log: Mutex::new(Some(log)),
        }
    }

    /// Starts the clock on the provider's first acknowledgment.
    pub fn started(&self, model: Option<&str>, micros_per_minute: Option<u64>) {
        self.picture.send_if_modified(|picture| {
            if picture.started.is_some() || picture.closed_at.is_some() {
                return false;
            }
            picture.started = Some((Instant::now(), model.map(str::to_owned), micros_per_minute));
            true
        });
    }

    /// A failed negotiation without an acknowledgment has no running clock to stop.
    pub fn has_started(&self) -> bool {
        self.picture.borrow().started.is_some()
    }

    /// Extends the person's current utterance.
    pub fn heard(&self, delta: &str) {
        self.picture.send_if_modified(|picture| {
            if delta.is_empty() || picture.closed_at.is_some() {
                return false;
            }
            picture.heard.push_str(delta);
            true
        });
    }

    /// Commits this utterance before admitting the next notification.
    pub async fn settled(
        &self,
        text: String,
        answer_id: Option<&str>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let log = self.log.lock().await;
        let Some(log) = log.as_ref() else {
            return Ok(());
        };
        if !text.is_empty() {
            log.record(&text, answer_id).await?;
        }
        self.picture.send_modify(|picture| {
            picture.sequence += 1;
            if answer_id.is_some() {
                picture.agent = Some((picture.sequence, text));
            } else {
                picture.heard.clear();
                picture.user = Some((picture.sequence, text));
            }
        });
        Ok(())
    }

    /// Stop the clock before scheduling storage or waiting for a final transcript.
    /// The first terminal observation wins even if another closer reaches the log first.
    pub fn end(
        self: &Arc<Self>,
        cause: End,
    ) -> impl Future<Output = Result<(), Box<dyn Error + Send + Sync>>> + Send + use<> {
        self.picture.send_if_modified(|picture| {
            if picture.closed_at.is_some() {
                return false;
            }
            picture.closed_at = Some(Instant::now());
            true
        });
        let call = Arc::clone(self);
        async move { call.settle_end(cause).await }
    }

    async fn settle_end(&self, cause: End) -> Result<(), Box<dyn Error + Send + Sync>> {
        const FAILED: &str = "Couldn't save the call duration.";
        let mut guard = self.log.lock().await;
        let Some(log) = guard.take() else {
            return if self.picture.borrow().storage_failed {
                Err(FAILED.into())
            } else {
                Ok(())
            };
        };
        let (started, ended) = {
            let picture = self.picture.borrow();
            (
                picture.started.clone(),
                picture
                    .closed_at
                    .expect("end stops the clock before settlement"),
            )
        };
        let result = match started {
            Some((start, model, rate)) => {
                log.duration(
                    model.as_deref(),
                    rate,
                    ended.saturating_duration_since(start),
                )
                .await
            }
            None => Ok(()),
        };
        drop(log);
        let session_id = self.session;
        let kind = VoiceCallEndedKind::Value;
        let cause = if result.is_err() {
            End::Error(NonEmptyText::new(FAILED.to_owned()).expect("the failure has words"))
        } else {
            cause
        };
        let frame = match cause {
            End::Stopped => VoiceCallFrame::Stopped(VoiceCallStoppedFrame {
                session_id,
                kind,
                cause: VoiceCallStoppedCause::Value,
            }),
            End::Closed(reason) => VoiceCallFrame::Closed(VoiceCallClosedFrame {
                session_id,
                kind,
                cause: VoiceCallClosedCause::Value,
                reason,
            }),
            End::Error(message) => VoiceCallFrame::Error(VoiceCallErrorFrame {
                session_id,
                kind,
                cause: VoiceCallErrorCause::Value,
                message,
            }),
        };
        self.picture.send_modify(|picture| {
            picture.storage_failed = result.is_err();
            picture.end = Some(frame);
        });
        result
    }

    /// Whether a stop or service close has already ended this call.
    pub fn is_ended(&self) -> bool {
        self.picture.borrow().end.is_some()
    }

    /// Release the peer disconnect watch as soon as the provider or a local stop ends the call.
    pub async fn wait_for_end(&self) {
        let mut picture = self.picture.subscribe();
        let _ended = picture.wait_for(|state| state.end.is_some()).await;
    }

    /// Replays the two latest settled texts in their original order, then the new utterance.
    pub fn subscribe(&self) -> impl Feed<Emission = VoiceCallFrame> + use<> {
        let session_id = self.session;
        let mut started = false;
        let mut through = 0;
        let mut heard = 0;
        PictureFeed {
            picture: self.picture.subscribe(),
            ended: false,
            take: move |picture: &Picture| {
                if !started && picture.started.is_some() {
                    started = true;
                    return Some((
                        VoiceCallFrame::Started(VoiceCallStartedFrame {
                            session_id,
                            kind: VoiceCallStartedKind::Value,
                        }),
                        false,
                    ));
                }
                if let Some((assistant, (sequence, text))) = [
                    (false, picture.user.as_ref()),
                    (true, picture.agent.as_ref()),
                ]
                .into_iter()
                .filter_map(|(assistant, done)| done.map(|done| (assistant, done)))
                .filter(|(_, done)| done.0 > through)
                .min_by_key(|(_, done)| done.0)
                {
                    through = *sequence;
                    let frame = if assistant {
                        VoiceCallFrame::AgentTranscriptDone(VoiceCallAgentTranscriptDoneFrame {
                            session_id,
                            kind: VoiceCallAgentTranscriptDoneKind::Value,
                            text: text.clone(),
                        })
                    } else {
                        heard = 0;
                        VoiceCallFrame::UserTranscriptDone(VoiceCallUserTranscriptDoneFrame {
                            session_id,
                            kind: VoiceCallUserTranscriptDoneKind::Value,
                            text: text.clone(),
                        })
                    };
                    return Some((frame, false));
                }
                if heard < picture.heard.len() {
                    let delta = picture.heard[heard..].to_owned();
                    heard = picture.heard.len();
                    return Some((
                        VoiceCallFrame::UserTranscriptDelta(VoiceCallUserTranscriptDeltaFrame {
                            session_id,
                            kind: VoiceCallUserTranscriptDeltaKind::Value,
                            delta,
                        }),
                        false,
                    ));
                }
                picture.end.clone().map(|frame| (frame, true))
            },
        }
    }
}
