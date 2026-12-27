//! A scripted Claude Code process: it records everything the driver writes to it and answers each
//! control request as scripted.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::command::ExitCode;
use sidekicks_contracts::run::control::{ProcessExit, ProcessExitWithCode};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Notify, oneshot};

use crate::session::errors::{ClaudeSessionError, ClaudeUnansweredCause};
use crate::session::process::ClaudeProcessListener;
use crate::session::transport::channel::{ClaudeControlGuard, ClaudeProcessChannel};
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::inbound::{
    ClaudeControlAnswer, ClaudeInboundAnswer, ClaudeInboundRequestId,
};
use crate::session::transport::user_message::{
    ClaudeUserFrame, ClaudeWriteAttempt, ClaudeWriteDelivery,
};

/// One thing the driver wrote to the scripted process, in the order written.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ScriptedWrite {
    /// A control request, as it serializes on the wire.
    Control(Value),
    /// An answer to a request the process sent.
    Answer {
        /// The request answered.
        request_id: String,
        /// The answer's payload.
        answer: Value,
    },
    /// A user message line, as it serializes on the wire.
    User(Value),
    /// The process was stopped, ending a running turn.
    Terminate,
    /// The process was closed as a session closes, its input ended first.
    Close,
}

/// How the scripted process answers one control request.
pub(crate) enum ScriptedAnswer {
    /// An answer carrying this response.
    Reply(Value),
    /// Claude Code's refusal.
    Refused,
    /// No answer before the request's deadline.
    Deadline,
    /// The request's write cut after some bytes.
    WriteCut,
}

/// A Claude Code process that records what the driver writes and answers as scripted: a control
/// request with no scripted answer is answered with an empty response once any hold scripted for it
/// lets go, a user line is written unless a hold or a failure was scripted for it, and a close
/// ends the process, whose exit its listener takes as a real reader hands it over.
#[derive(Default)]
pub(crate) struct ScriptedChannel {
    writes: Mutex<Vec<ScriptedWrite>>,
    answers: Mutex<HashMap<String, VecDeque<ScriptedAnswer>>>,
    control_holds: Mutex<HashMap<String, VecDeque<oneshot::Receiver<()>>>>,
    user_holds: Mutex<VecDeque<oneshot::Receiver<()>>>,
    user_failures: Mutex<VecDeque<ClaudeWriteDelivery>>,
    answer_failures: Mutex<VecDeque<ClaudeWriteDelivery>>,
    close_holds: Mutex<VecDeque<oneshot::Receiver<()>>>,
    listener: Mutex<Option<Arc<dyn ClaudeProcessListener>>>,
    // Wakes a wait for a write on each one recorded.
    written: Notify,
}

impl ScriptedChannel {
    /// Scripts the next answer to a control request of `subtype`.
    pub(crate) fn answer(&self, subtype: &str, answer: ScriptedAnswer) {
        lock(&self.answers)
            .entry(subtype.to_owned())
            .or_default()
            .push_back(answer);
    }

    /// Holds the answer to the next control request of `subtype` until the returned sender fires or
    /// drops; the request is recorded as its write starts.
    pub(crate) fn hold_next_control(&self, subtype: &str) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        lock(&self.control_holds)
            .entry(subtype.to_owned())
            .or_default()
            .push_back(held);
        release
    }

    /// Holds the next user line's write until the returned sender fires or drops; the line is
    /// recorded as its write starts.
    pub(crate) fn hold_next_user_write(&self) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        lock(&self.user_holds).push_back(held);
        release
    }

    /// Holds the next close until the returned sender fires or drops; the stop is recorded as the
    /// close starts.
    pub(crate) fn hold_next_close(&self) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        lock(&self.close_holds).push_back(held);
        release
    }

    /// Hands the exit of a later close or terminate to `listener`, the listener of the start that
    /// brought the process up; the process exits once.
    pub(super) fn hand_exit_to(&self, listener: Arc<dyn ClaudeProcessListener>) {
        *lock(&self.listener) = Some(listener);
    }

    /// Fails the next user line's write as `delivery`.
    pub(crate) fn fail_next_user_write(&self, delivery: ClaudeWriteDelivery) {
        lock(&self.user_failures).push_back(delivery);
    }

    /// Fails the next answer's write to a request the process sent as `delivery`.
    pub(crate) fn fail_next_answer(&self, delivery: ClaudeWriteDelivery) {
        lock(&self.answer_failures).push_back(delivery);
    }

    /// The answer the driver wrote to the request `request_id` the process sent, waiting until it
    /// is written.
    pub(crate) async fn answer_to(&self, request_id: &str) -> Value {
        loop {
            let written = self.written.notified();
            if let Some(answer) = self.written_answer(request_id) {
                return answer;
            }
            written.await;
        }
    }

    /// The answer written so far to the request `request_id`, `None` while it is unanswered.
    pub(crate) fn written_answer(&self, request_id: &str) -> Option<Value> {
        self.answers()
            .into_iter()
            .find_map(|(answered, answer)| (answered == request_id).then_some(answer))
    }

    /// Every answer written so far, each beside the id of the request it answers, in order.
    pub(crate) fn answers(&self) -> Vec<(String, Value)> {
        self.writes()
            .into_iter()
            .filter_map(|write| match write {
                ScriptedWrite::Answer { request_id, answer } => Some((request_id, answer)),
                ScriptedWrite::Control(_)
                | ScriptedWrite::User(_)
                | ScriptedWrite::Terminate
                | ScriptedWrite::Close => None,
            })
            .collect()
    }

    /// Everything written so far, in order.
    pub(crate) fn writes(&self) -> Vec<ScriptedWrite> {
        lock(&self.writes).clone()
    }

    /// The control requests written so far, in order.
    pub(crate) fn control_requests(&self) -> Vec<Value> {
        self.writes()
            .into_iter()
            .filter_map(|write| match write {
                ScriptedWrite::Control(request) => Some(request),
                ScriptedWrite::Answer { .. }
                | ScriptedWrite::User(_)
                | ScriptedWrite::Terminate
                | ScriptedWrite::Close => None,
            })
            .collect()
    }

    /// The user lines written so far, in order.
    pub(crate) fn user_frames(&self) -> Vec<Value> {
        self.writes()
            .into_iter()
            .filter_map(|write| match write {
                ScriptedWrite::User(frame) => Some(frame),
                ScriptedWrite::Control(_)
                | ScriptedWrite::Answer { .. }
                | ScriptedWrite::Terminate
                | ScriptedWrite::Close => None,
            })
            .collect()
    }

    fn record(&self, write: ScriptedWrite) {
        lock(&self.writes).push(write);
        self.written.notify_waiters();
    }
}

impl ClaudeProcessChannel for ScriptedChannel {
    fn send_control_request_if(
        &self,
        request: ClaudeControlRequest,
        current: Option<ClaudeControlGuard>,
        answer_by: Option<tokio::time::Instant>,
    ) -> BoxFuture<'_, Result<ClaudeControlAnswer, ClaudeSessionError>> {
        if current.is_some_and(|check| !check()) {
            return std::future::ready(Err(ClaudeSessionError::InputUnwritable(
                io::ErrorKind::Interrupted.into(),
            )))
            .boxed();
        }
        let wire = serde_json::to_value(&request).expect("a control request serializes");
        let subtype = wire
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.record(ScriptedWrite::Control(wire));
        let answer = lock(&self.answers)
            .get_mut(&subtype)
            .and_then(VecDeque::pop_front);
        let hold = lock(&self.control_holds)
            .get_mut(&subtype)
            .and_then(VecDeque::pop_front);
        let control_subtype = request.subtype();
        // A settings read no test scripted answers as a process whose settings add nothing.
        let answer = answer.or_else(|| {
            (subtype == "get_settings").then(|| ScriptedAnswer::Reply(json!({"sources": []})))
        });
        async move {
            if let Some(hold) = hold {
                // A dropped sender releases the answer too.
                if let Some(deadline) = answer_by {
                    tokio::time::timeout_at(deadline, hold)
                        .await
                        .map_err(|_| ClaudeSessionError::Unanswered {
                            subtype: control_subtype,
                            cause: ClaudeUnansweredCause::Deadline,
                        })?
                        .unwrap_or(());
                } else {
                    hold.await.unwrap_or(());
                }
            }
            match answer {
                None => Ok(ClaudeControlAnswer::default()),
                Some(ScriptedAnswer::Reply(response)) => {
                    let mut answer = ClaudeControlAnswer {
                        response: Some(
                            serde_json::value::to_raw_value(&response)
                                .expect("a scripted response serializes"),
                        ),
                        ..ClaudeControlAnswer::default()
                    };
                    if let Some(listener) = lock(&self.listener).as_ref() {
                        listener.observe_answer(control_subtype, &mut answer);
                    }
                    Ok(answer)
                }
                Some(ScriptedAnswer::Refused) => Err(ClaudeSessionError::ControlRequestRefused {
                    subtype: control_subtype,
                    provider_error: "refused".to_owned(),
                    provider_error_code: None,
                }),
                Some(ScriptedAnswer::Deadline) => Err(ClaudeSessionError::Unanswered {
                    subtype: control_subtype,
                    cause: ClaudeUnansweredCause::Deadline,
                }),
                Some(ScriptedAnswer::WriteCut) => Err(ClaudeSessionError::Unanswered {
                    subtype: control_subtype,
                    cause: ClaudeUnansweredCause::WriteCut,
                }),
            }
        }
        .boxed()
    }

    fn answer_inbound_request(
        &self,
        request_id: ClaudeInboundRequestId,
        answer: ClaudeInboundAnswer,
    ) -> BoxFuture<'_, ClaudeWriteAttempt> {
        if request_id.withdrawn.is_cancelled()
            || request_id
                .agent_notes
                .as_ref()
                .is_some_and(|grant| !(grant.current)())
        {
            return async {
                ClaudeWriteAttempt::Failed {
                    delivery: ClaudeWriteDelivery::Unsent,
                    cause: io::ErrorKind::NotConnected.into(),
                }
            }
            .boxed();
        }
        if request_id.tool.is_some_and(|current| !current()) {
            return async {
                ClaudeWriteAttempt::Failed {
                    delivery: ClaudeWriteDelivery::Unsent,
                    cause: io::ErrorKind::Interrupted.into(),
                }
            }
            .boxed();
        }
        let answer = match answer {
            Ok(answer) => serde_json::from_str(answer.get()).expect("an answer is JSON"),
            Err(error) => {
                let (error, code) = error.detail();
                serde_json::json!({"subtype":"error", "error": error, "error_code": code})
            }
        };
        self.record(ScriptedWrite::Answer {
            request_id: request_id.wire,
            answer,
        });
        let attempt = match lock(&self.answer_failures).pop_front() {
            None => ClaudeWriteAttempt::Written,
            Some(delivery) => ClaudeWriteAttempt::Failed {
                delivery,
                cause: io::Error::from(io::ErrorKind::BrokenPipe),
            },
        };
        async { attempt }.boxed()
    }

    fn write_user_frame(&self, frame: ClaudeUserFrame) -> BoxFuture<'_, ClaudeWriteAttempt> {
        if let Some(hand) = &frame.continuation {
            hand.queued();
        }
        self.record(ScriptedWrite::User(
            serde_json::to_value(&frame).expect("a user frame serializes"),
        ));
        let hold = lock(&self.user_holds).pop_front();
        let failure = lock(&self.user_failures).pop_front();
        async move {
            if let Some(hold) = hold {
                // A dropped sender releases the write too.
                hold.await.unwrap_or(());
            }
            if let Some(hand) = frame.continuation {
                hand.finish(failure.map_or(Ok(()), Err));
            }
            match failure {
                None => ClaudeWriteAttempt::Written,
                Some(delivery) => ClaudeWriteAttempt::Failed {
                    delivery,
                    cause: io::Error::from(io::ErrorKind::BrokenPipe),
                },
            }
        }
        .boxed()
    }

    fn terminate(&self) -> BoxFuture<'_, ()> {
        self.record(ScriptedWrite::Terminate);
        self.exit("terminated");
        async {}.boxed()
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.record(ScriptedWrite::Close);
        let hold = lock(&self.close_holds).pop_front();
        async move {
            if let Some(hold) = hold {
                drop(hold.await);
            }
            self.exit("closed");
        }
        .boxed()
    }
}

impl ScriptedChannel {
    // Hands the process's code-0 exit, with `output_tail`, to the start's listener, as a real
    // reader does after its last frame; a process already exited hands nothing.
    fn exit(&self, output_tail: &str) {
        let listener = lock(&self.listener).take();
        if let Some(listener) = listener {
            listener.take_exit(Ok(ProcessExit::Code(ProcessExitWithCode {
                exit_code: ExitCode::new(0).expect("zero is a safe integer"),
                signal: None,
                silent_seconds: None,
                output_tail: FreeFormText::new(output_tail.to_owned()).expect("the tail fits"),
            })));
        }
    }
}
