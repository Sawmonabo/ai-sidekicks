//! One retry before recognition. After the first words the audio buffer is released and
//! no frame can be replayed. Graceful stop drains admitted frames before closing the stream.

use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use sidekicks_contracts::voice::{
    VOICE_DICTATION_FRAME_MAX_BYTES, VoiceDictationFailure, VoiceDictationFailureReason as Reason,
    VoiceDictationServiceError, VoiceServiceErrorReason,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::voice::recording::{RecordingRequest, Stop};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use tokio_tungstenite::tungstenite::Message;

use super::socket::{self, Failed, Speech};
use super::{ClaudeDriver, Connection, failure};

pub(super) const SILENCE: Duration = Duration::from_secs(15);
const LIMIT: Duration = Duration::from_secs(120);
const GRACE: Duration = Duration::from_secs(3);
const KEEP_ALIVE: Duration = Duration::from_secs(8);
const KEEP: &str = r#"{"type":"KeepAlive"}"#;
const CLOSE: &str = r#"{"type":"CloseStream"}"#;
const REPLAY_BYTES: usize = 160_000;

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Reply {
    TranscriptInterim {
        data: String,
    },
    TranscriptText {
        data: String,
    },
    TranscriptEndpoint,
    TranscriptError {
        description: String,
    },
    #[serde(rename = "error")]
    Error {
        message: String,
    },
    #[serde(other)]
    Other,
}

struct Capture {
    began: Instant,
    last_words: Instant,
    heard_sound: bool,
    has_words: bool,
    // Present only until first words or the one retry, whichever comes first.
    replay: Option<Vec<u8>>,
    closing: Option<Instant>,
}

enum Failure {
    Network,
    Refused(Reason),
    Service(NonEmptyText),
}

impl Capture {
    fn deadline(&self) -> Instant {
        self.closing
            .unwrap_or_else(|| (self.began + LIMIT).min(self.last_words + SILENCE))
    }

    fn remember(&mut self, bytes: &[u8]) {
        if !self.has_words {
            self.heard_sound |= bytes.iter().any(|sample| *sample != 0);
            if let Some(replay) = &mut self.replay {
                // A short frame can leave space for just part of the next one.
                // Both lengths are even, so this never splits a PCM sample.
                let keep = (REPLAY_BYTES - replay.len()).min(bytes.len());
                replay.extend_from_slice(&bytes[..keep]);
            }
        }
    }

    fn finish(&self) -> Option<VoiceDictationFailure> {
        let end = self
            .closing
            .map_or_else(Instant::now, |deadline| deadline - GRACE);
        if self.has_words {
            None
        } else if self.heard_sound {
            Some(failure(Reason::NoSpeech))
        } else if end.saturating_duration_since(self.began) > Duration::from_secs(2) {
            Some(failure(Reason::NoSound))
        } else {
            None
        }
    }

    fn receive(
        &mut self,
        request: &RecordingRequest,
        connection: &Connection,
        text: &str,
    ) -> Result<(), Failure> {
        // A malformed reply can contain the transcript. Only its failure category may escape.
        let reply = serde_json::from_str::<Reply>(text).map_err(|_invalid| Failure::Network)?;
        let safe = |message: String| message.replace(connection.token.as_str(), "[redacted]");
        match reply {
            Reply::TranscriptInterim { data } | Reply::TranscriptText { data }
                if !data.is_empty() =>
            {
                self.replay = None;
                self.has_words = true;
                self.last_words = Instant::now();
                request.outlet.interim(safe(data));
            }
            Reply::TranscriptEndpoint => request.outlet.commit(),
            Reply::TranscriptError {
                description: message,
            }
            | Reply::Error { message } => {
                return Err(
                    NonEmptyText::new(safe(message)).map_or(Failure::Network, Failure::Service)
                );
            }
            Reply::TranscriptInterim { .. } | Reply::TranscriptText { .. } | Reply::Other => {}
        }
        Ok(())
    }

    async fn record(
        &mut self,
        driver: &ClaudeDriver,
        request: &mut RecordingRequest,
    ) -> Result<(), Failure> {
        let connection = match timeout_at(self.deadline(), driver.speech_connection(request)).await
        {
            Ok(Ok(Some(connection))) => connection,
            Ok(Ok(None)) => return Err(Failure::Refused(Reason::SignInRefused)),
            Ok(Err(_)) | Err(_) => return Err(Failure::Network),
        };
        let result = self.attempt(request, &connection, Bytes::new()).await;
        let can_retry = matches!(result, Err(Failure::Network | Failure::Service(_)))
            && self.closing.is_none()
            && *request.stop.borrow() == Stop::Open;
        if can_retry && let Some(audio) = self.replay.take() {
            sleep(Duration::from_millis(250)).await;
            if *request.stop.borrow() == Stop::Open && self.began.elapsed() < LIMIT {
                self.last_words = Instant::now();
                return self.attempt(request, &connection, Bytes::from(audio)).await;
            }
        }
        result
    }

    async fn attempt(
        &mut self,
        request: &mut RecordingRequest,
        connection: &Connection,
        mut replay: Bytes,
    ) -> Result<(), Failure> {
        let mut socket = match timeout_at(self.deadline(), socket::open(connection)).await {
            Ok(Ok(socket)) => socket,
            Ok(Err(Failed::SignIn)) => return Err(Failure::Refused(Reason::SignInRefused)),
            Ok(Err(Failed::Refused)) => return Err(Failure::Refused(Reason::NotSent)),
            Ok(Err(Failed::Connection)) | Err(_) => return Err(Failure::Network),
        };
        send(&mut socket, Message::Text(KEEP.into()), self.deadline()).await?;
        let mut keep = Instant::now() + KEEP_ALIVE;
        while !replay.is_empty() {
            let frame = replay.split_to(replay.len().min(VOICE_DICTATION_FRAME_MAX_BYTES));
            send(&mut socket, Message::Binary(frame), self.deadline()).await?;
        }
        drop(replay);
        loop {
            tokio::select! {
                () = sleep_until(self.deadline()) => {
                    if self.closing.is_some() {
                        break;
                    }
                    self.closing = Some(Instant::now() + GRACE);
                    send(&mut socket, Message::Text(CLOSE.into()), self.deadline()).await?;
                }
                () = sleep_until(keep), if self.closing.is_none() => {
                    send(&mut socket, Message::Text(KEEP.into()), self.deadline()).await?;
                    keep = Instant::now() + KEEP_ALIVE;
                }
                frame = request.audio.recv(), if self.closing.is_none() => {
                    let outgoing = if let Some(frame) = frame {
                        let bytes = frame.take();
                        self.remember(&bytes);
                        Message::Binary(bytes)
                    } else {
                        let stopped = match *request.stop.borrow() {
                            Stop::Finish(at) => at,
                            Stop::Cancel | Stop::Open => Instant::now(),
                        };
                        self.closing = Some(stopped + GRACE);
                        Message::Text(CLOSE.into())
                    };
                    send(&mut socket, outgoing, self.deadline()).await?;
                }
                incoming = socket.next() => match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Text(text))) => self.receive(request, connection, &text)?,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => return Err(Failure::Network),
                }
            }
        }
        Ok(())
    }
}

async fn send(socket: &mut Speech, message: Message, deadline: Instant) -> Result<(), Failure> {
    timeout_at(deadline, socket.send(message))
        .await
        .map_err(|_elapsed| Failure::Network)?
        .map_err(|_transport| Failure::Network)
}

/// A stop also bounds attempts that have not finished opening or sending a frame.
async fn close_deadline(mut stop: watch::Receiver<Stop>) {
    let at = match stop.wait_for(|signal| *signal != Stop::Open).await {
        Ok(signal) => match *signal {
            Stop::Finish(at) => at,
            Stop::Cancel | Stop::Open => return,
        },
        Err(_) => return,
    };
    sleep_until(at + GRACE).await;
}

pub(super) async fn run(
    driver: &ClaudeDriver,
    mut request: RecordingRequest,
) -> Option<VoiceDictationFailure> {
    let began = Instant::now();
    let mut capture = Capture {
        began,
        last_words: began,
        heard_sound: false,
        has_words: false,
        replay: Some(Vec::new()),
        closing: None,
    };
    // One stop deadline covers setup, the socket, any retry and the final drain.
    let mut cancel = request.stop.clone();
    let stopped = close_deadline(request.stop.clone());
    let result = tokio::select! {
        biased;
        _ = cancel.wait_for(|signal| *signal == Stop::Cancel) => return None,
        () = stopped => return if capture.closing.is_some() || capture.has_words {
            capture.finish()
        } else {
            Some(failure(Reason::NotSent))
        },
        result = capture.record(driver, &mut request) => result,
    };
    match result {
        Ok(()) => capture.finish(),
        Err(Failure::Network) if capture.closing.is_some() => capture.finish(),
        Err(Failure::Network) => Some(failure(Reason::NotSent)),
        Err(Failure::Refused(reason)) => Some(failure(reason)),
        Err(Failure::Service(message)) => Some(VoiceDictationFailure::ServiceError(
            VoiceDictationServiceError {
                reason: VoiceServiceErrorReason::Value,
                message,
            },
        )),
    }
}
