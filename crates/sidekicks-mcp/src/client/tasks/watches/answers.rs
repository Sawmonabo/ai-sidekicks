//! The replies a tool server's question takes: a plain call's, sent once to the request waiting
//! on it, and a 2025-11-25 task's, kept for the task's next ask when no request waits. A reply is
//! the person's answers or the form closed unanswered, which the request's answer carries on.

use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::Value;
use sidekicks_provider::port::question::{
    QuestionReply, ToolServerAnswerDelivery, ToolServerQuestionAnswer,
};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use crate::client::tasks::watches::QuestionOutcome;

/// The reply to an elicitation a plain call's request waits on, sent to the waiting request once.
pub(in crate::client) struct ElicitationAnswer {
    sender: Mutex<Option<oneshot::Sender<QuestionReply>>>,
}

impl ElicitationAnswer {
    /// A reply to an elicitation, and what it comes to: the person's reply once given, or
    /// withdrawn when the answerer is dropped unsent.
    pub(in crate::client) fn open() -> (
        Arc<dyn ToolServerQuestionAnswer>,
        impl Future<Output = QuestionOutcome>,
    ) {
        let (sender, replied) = oneshot::channel();
        let answer = Arc::new(Self {
            sender: Mutex::new(Some(sender)),
        });
        (answer, question_outcome(replied))
    }
}

/// What a question comes to: the reply `replied` receives, or withdrawn when its sender is
/// dropped unsent.
async fn question_outcome(replied: oneshot::Receiver<QuestionReply>) -> QuestionOutcome {
    match replied.await {
        Ok(reply) => QuestionOutcome::Replied(reply),
        Err(_withdrawn) => QuestionOutcome::Withdrawn,
    }
}

impl ToolServerQuestionAnswer for ElicitationAnswer {
    fn answer(
        &self,
        reply: QuestionReply,
    ) -> BoxFuture<'_, Result<ToolServerAnswerDelivery, Box<dyn Error + Send + Sync>>> {
        let sender = lock(&self.sender).take();
        let sent = match sender {
            Some(sender) => sender
                .send(reply)
                .map(|()| ToolServerAnswerDelivery::Delivered)
                .map_err(|_unsent| "the tool server's request no longer waits".into()),
            None => Err("the question was answered already".into()),
        };
        async move { sent }.boxed()
    }
}

/// The reply to a 2025-11-25 task's question: sent to the server's request waiting on it, or kept
/// for the task's next ask of the same form when none waits.
pub(super) struct V1TaskAnswer {
    /// The question's form, without its `_meta`.
    pub(super) params: Value,
    /// Where the reply goes, or is kept.
    pub(super) state: Mutex<V1TaskAnswerState>,
}

/// Where a 2025-11-25 task's reply goes: the request waiting on it, or kept for the next ask.
#[derive(Default)]
pub(super) struct V1TaskAnswerState {
    /// The request waiting on the reply, while one does.
    waiting: Option<oneshot::Sender<QuestionReply>>,
    /// The reply no request waited on, kept for the next ask.
    kept: Option<QuestionReply>,
    /// Whether the reply went to a request, after which no reply is taken.
    is_sent: bool,
}

impl V1TaskAnswerState {
    /// What the reply still to come comes to, a request now waiting on it.
    pub(super) fn wait(&mut self) -> impl Future<Output = QuestionOutcome> + use<> {
        let (sender, replied) = oneshot::channel();
        self.waiting = Some(sender);
        question_outcome(replied)
    }
}

impl V1TaskAnswer {
    /// Whether the person's reply is kept, no request having taken it.
    pub(super) fn has_kept_answer(&self) -> bool {
        lock(&self.state).kept.is_some()
    }

    /// The kept reply, now taken as sent; else what the reply still to come comes to, a request
    /// now waiting on it.
    pub(super) fn take_kept_or_wait(
        &self,
    ) -> Result<QuestionReply, impl Future<Output = QuestionOutcome> + use<>> {
        let mut state = lock(&self.state);
        match state.kept.take() {
            Some(reply) => {
                state.is_sent = true;
                Ok(reply)
            }
            None => Err(state.wait()),
        }
    }
}

impl ToolServerQuestionAnswer for V1TaskAnswer {
    fn answer(
        &self,
        reply: QuestionReply,
    ) -> BoxFuture<'_, Result<ToolServerAnswerDelivery, Box<dyn Error + Send + Sync>>> {
        let mut state = lock(&self.state);
        let delivery = if state.is_sent {
            Err("the question was answered already".into())
        } else {
            let unsent = match state.waiting.take() {
                Some(waiting) => waiting.send(reply).err(),
                None => Some(reply),
            };
            match unsent {
                None => {
                    state.is_sent = true;
                    Ok(ToolServerAnswerDelivery::Delivered)
                }
                // No request waits; a newer reply replaces a kept one.
                Some(reply) => {
                    state.kept = Some(reply);
                    Ok(ToolServerAnswerDelivery::Kept)
                }
            }
        };
        drop(state);
        async move { delivery }.boxed()
    }
}
