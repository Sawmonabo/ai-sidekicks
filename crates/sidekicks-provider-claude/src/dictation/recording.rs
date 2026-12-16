//! One retry before recognition. After the first words the audio buffer is released and
//! no frame can be replayed. Graceful stop drains admitted frames before closing the stream.

use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use sidekicks_contracts::voice::{
    VoiceDictationFailure, VoiceDictationFailureReason as Reason, VoiceDictationServiceError,
    VoiceServiceErrorReason,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::voice::recording::{RecordingRequest, Stop};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use tokio_tungstenite::tungstenite::Message;

use super::socket::{self, Failed, Speech};
use super::{Connection, failure};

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
    replay: Vec<Bytes>,
    held_bytes: usize,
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

    fn remember(&mut self, bytes: &Bytes) {
        if !self.has_words {
            self.heard_sound |= bytes.iter().any(|sample| *sample != 0);
            if self.held_bytes < REPLAY_BYTES {
                self.replay.push(bytes.clone());
                self.held_bytes += bytes.len();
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
                self.replay.clear();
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

    async fn attempt(
        &mut self,
        request: &mut RecordingRequest,
        connection: &Connection,
    ) -> Result<(), Failure> {
        match timeout_at(self.deadline(), socket::open(connection)).await {
            Ok(Ok(socket)) => self.stream(request, connection, socket).await,
            Ok(Err(Failed::SignIn)) => Err(Failure::Refused(Reason::SignInRefused)),
            Ok(Err(Failed::Refused)) => Err(Failure::Refused(Reason::NotSent)),
            Ok(Err(Failed::Connection)) | Err(_) => Err(Failure::Network),
        }
    }

    async fn stream(
        &mut self,
        request: &mut RecordingRequest,
        connection: &Connection,
        mut socket: Speech,
    ) -> Result<(), Failure> {
        send(&mut socket, Message::Text(KEEP.into()), self.deadline()).await?;
        let mut keep = Instant::now() + KEEP_ALIVE;
        for frame in &self.replay {
            send(&mut socket, Message::Binary(frame.clone()), self.deadline()).await?;
        }
        loop {
            tokio::select! {
                ()=sleep_until(self.deadline())=>{
                    if self.closing.is_some(){break}
                    self.closing=Some(Instant::now()+GRACE);
                    send(&mut socket,Message::Text(CLOSE.into()),self.deadline()).await?;
                }
                ()=sleep_until(keep),if self.closing.is_none()=>{
                    send(&mut socket,Message::Text(KEEP.into()),self.deadline()).await?;
                    keep=Instant::now()+KEEP_ALIVE;
                }
                frame=request.audio.recv(),if self.closing.is_none()=>{
                    let outgoing=if let Some(frame)=frame{
                        let bytes=frame.take();
                        self.remember(&bytes);
                        Message::Binary(bytes)
                    }else{
                        let stopped = match *request.stop.borrow() {
                            Stop::Finish(at) => at,
                            Stop::Cancel | Stop::Open => Instant::now(),
                        };
                        self.closing=Some(stopped+GRACE);
                        Message::Text(CLOSE.into())
                    };
                    send(&mut socket,outgoing,self.deadline()).await?;
                }
                incoming=socket.next()=>match incoming {
                    Some(Ok(Message::Close(_)))|None=>break,
                    Some(Ok(Message::Text(text)))=>self.receive(request,connection,&text)?,
                    Some(Ok(_))=>{}
                    Some(Err(_))=>return Err(Failure::Network),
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
pub(super) async fn close_deadline(mut stop: watch::Receiver<Stop>) {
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
    request: &mut RecordingRequest,
    connection: Connection,
    began: Instant,
) -> Option<VoiceDictationFailure> {
    let mut capture = Capture {
        began,
        last_words: began,
        heard_sound: false,
        has_words: false,
        replay: Vec::new(),
        held_bytes: 0,
        closing: None,
    };
    let mut retried = false;
    let stopped = close_deadline(request.stop.clone());
    tokio::pin!(stopped);
    loop {
        let result = tokio::select! {
            result = capture.attempt(request, &connection) => result,
            ()=&mut stopped => return if capture.closing.is_some() || capture.has_words {
                capture.finish()
            } else {
                Some(failure(Reason::NotSent))
            }
        };
        match result {
            Ok(()) => return capture.finish(),
            Err(Failure::Network) if capture.closing.is_some() => return capture.finish(),
            Err(Failure::Refused(reason)) => return Some(failure(reason)),
            Err(Failure::Network | Failure::Service(_))
                if !retried
                    && !capture.has_words
                    && capture.closing.is_none()
                    && began.elapsed() < LIMIT =>
            {
                retried = true;
                sleep(Duration::from_millis(250)).await;
                capture.last_words = Instant::now();
            }
            Err(Failure::Service(message)) => {
                return Some(VoiceDictationFailure::ServiceError(
                    VoiceDictationServiceError {
                        reason: VoiceServiceErrorReason::Value,
                        message,
                    },
                ));
            }
            Err(Failure::Network) => return Some(failure(Reason::NotSent)),
        }
    }
}
