//! The user message a Claude Code process reads on its input in streaming-input mode: the words,
//! with any pictures as their own blocks, under the uuid a withdraw and a conversation cut address
//! it by, and how far a failed write of one got.

use std::io;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::text::is_blank;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::held_run_continue::ContinueDispatch;
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::run::posture::opening::OpeningWrite;
use sidekicks_std::mutex_lock::lock;

use crate::session::errors::ClaudeSessionError;

/// The sentence a message refused as a reset carries.
const CLAUDE_RESET_REFUSAL_SENTENCE: &str =
    "A session is not reset in place. Start a new session instead.";

/// One user message line as Claude Code's stream-json input reads it.
#[derive(Serialize)]
pub(crate) struct ClaudeUserFrame {
    /// Local evidence for a held answer. Never sent in the provider's message.
    #[serde(skip)]
    pub(crate) continuation: Option<ClaudeContinueWrite>,
    #[serde(skip)]
    checks: Vec<FrameCheck>,
    /// Always `user`.
    #[serde(rename = "type")]
    frame_type: ClaudeUserFrameType,
    /// The message's id.
    pub(crate) uuid: String,
    /// The message.
    message: ClaudeUserMessage,
    /// Set only on text the daemon composed, so a leading `/` or an `@path` in it reaches the model
    /// as written.
    #[serde(skip_serializing_if = "Option::is_none")]
    client_composed: Option<bool>,
    /// When a running turn reads the message; absent, Claude Code's own order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) priority: Option<ClaudeMessagePriority>,
    /// Set only on text a person typed, so Claude Code counts it as the person's own message.
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<ClaudeMessageOrigin>,
}

impl ClaudeUserFrame {
    /// The person's slash command can launch a fork without a parent tool call.
    pub(crate) fn is_typed_command(&self) -> bool {
        if self.origin != Some(ClaudeMessageOrigin::Human) {
            return false;
        }
        let text = match &self.message.content {
            ClaudeUserContent::Text(text) => text,
            ClaudeUserContent::Blocks(blocks) => {
                let Some(ClaudeUserContentBlock::Text { text }) = blocks.first() else {
                    return false;
                };
                text
            }
        };
        matches!(
            crate::run::start::ClaudeCommandCheck::read(text, false),
            crate::run::start::ClaudeCommandCheck::Typed(_)
                | crate::run::start::ClaudeCommandCheck::CustomNew
        )
    }

    /// Check ownership before the first byte, without making a steer withdrawable.
    /// On a guarded turn the same checks also see the number of bytes accepted.
    pub(crate) fn require_current(
        &mut self,
        check: impl Fn(usize) -> io::Result<()> + Send + 'static,
    ) {
        self.checks.push(Box::new(check));
    }

    /// Keep the input withdrawable through flush, sharing any existing settlement.
    pub(crate) fn require_until_written(
        &mut self,
        check: impl Fn(usize) -> io::Result<()> + Send + 'static,
    ) {
        self.continuation
            .get_or_insert_with(|| ClaudeContinueWrite::new(None, || true, |_| {}));
        self.require_current(check);
    }

    /// Share the checks between the writer and a caller reclaiming a queued line.
    pub(crate) fn into_write(self) -> Option<ClaudeUserWrite> {
        if self.continuation.is_none() && self.checks.is_empty() {
            return None;
        }
        Some(ClaudeUserWrite {
            checks: Arc::new(Mutex::new(self.checks)),
            continuation: self.continuation,
        })
    }
}

/// Who wrote a user message, as Claude Code's input reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ClaudeMessageOrigin {
    /// A person.
    Human,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ClaudeUserFrameType {
    User,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct ClaudeUserMessage {
    role: ClaudeUserFrameType,
    content: ClaudeUserContent,
}

// The words alone, or blocks when the message carries files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
enum ClaudeUserContent {
    Text(String),
    Blocks(Vec<ClaudeUserContentBlock>),
}

/// One block of a user message's content: words, or a picture as its own bytes in base64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ClaudeUserContentBlock {
    /// Words.
    Text {
        /// The words.
        text: String,
    },
    /// A picture.
    Image {
        /// Its bytes.
        source: ClaudePictureSource,
    },
}

/// A picture's bytes, in base64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ClaudePictureSource {
    /// Inline.
    Base64 {
        /// Its format.
        media_type: ClaudePictureMediaType,
        /// Its bytes in base64.
        data: String,
    },
}

/// The picture formats Claude Code's image block takes, read from and written as their media
/// types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ClaudePictureMediaType {
    /// JPEG.
    #[serde(rename = "image/jpeg")]
    Jpeg,
    /// PNG.
    #[serde(rename = "image/png")]
    Png,
    /// GIF.
    #[serde(rename = "image/gif")]
    Gif,
    /// WebP.
    #[serde(rename = "image/webp")]
    Webp,
}

/// The priority a message is written with when Claude Code should not read it at the running
/// turn's next step, which a message carrying none gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClaudeMessagePriority {
    /// At once, stopping what the turn is doing: a person's `Send now`.
    Now,
    /// Never in the running turn: at its end, as the next turn, ahead of a job that came due
    /// meanwhile.
    Later,
}

/// How far a failed write got: nothing written, or anything at or after the hand-off, since a
/// partial line can be read as a whole message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeWriteDelivery {
    /// No byte reached the process.
    Unsent,
    /// Some bytes may have reached it, so it may act on them.
    Indeterminate,
}

/// The settled outcome of one write to the process's input, reported rather than raised, since a
/// raised failure cannot tell "nothing left" from "the bytes are gone and a turn may be running".
#[derive(Debug)]
pub(crate) enum ClaudeWriteAttempt {
    /// The whole line was written.
    Written,
    /// The write failed.
    Failed {
        /// How far it got.
        delivery: ClaudeWriteDelivery,
        /// Why.
        cause: io::Error,
    },
}

/// Recover a local refusal after the caller has undone an unsent user frame.
pub(crate) fn unsent_input(cause: io::Error) -> DriverError {
    cause
        .downcast::<DriverError>()
        .unwrap_or_else(|cause| ClaudeSessionError::InputUnwritable(cause).into())
}

type FrameCheck = Box<dyn Fn(usize) -> io::Result<()> + Send>;

/// Admission checks survive settlement so an unsent take-back keeps its refusal.
#[derive(Clone)]
pub(crate) struct ClaudeUserWrite {
    checks: Arc<Mutex<Vec<FrameCheck>>>,
    /// Only turns with an explicit hold can withdraw an already claimed input.
    pub(crate) continuation: Option<ClaudeContinueWrite>,
}

impl ClaudeUserWrite {
    /// Preserve local refusals ahead of withdrawal and the pipe deadline.
    pub(crate) fn check(&self, accepted: usize) -> io::Result<bool> {
        if accepted == 0 || self.continuation.is_some() {
            for check in lock(&self.checks).iter() {
                check(accepted)?;
            }
        }
        Ok(self
            .continuation
            .as_ref()
            .is_none_or(ClaudeContinueWrite::current))
    }
}

/// The queued caller and the writer can each finish this hand. Only the one
/// that took the line decides whether to keep the continued turn.
#[derive(Clone)]
pub(crate) struct ClaudeContinueWrite {
    /// A one-shot opening remains revocable until stdin accepts its first byte.
    pub(crate) opening: Option<OpeningWrite>,
    owner: Arc<Mutex<Option<ContinueOwner>>>,
    withdrawn: tokio_util::sync::CancellationToken,
}

struct ContinueOwner {
    current: Box<dyn Fn() -> bool + Send>,
    dispatch: Option<ContinueDispatch>,
    settle: Box<dyn FnOnce(bool) + Send>,
}

impl ClaudeContinueWrite {
    /// Keep the stream's previous turn until the line leaves or is withdrawn.
    pub(crate) fn new(
        dispatch: Option<ContinueDispatch>,
        current: impl Fn() -> bool + Send + 'static,
        settle: impl FnOnce(bool) + Send + 'static,
    ) -> Self {
        Self {
            opening: None,
            owner: Arc::new(Mutex::new(Some(ContinueOwner {
                current: Box::new(current),
                dispatch,
                settle: Box::new(settle),
            }))),
            withdrawn: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// A blocked writer must check the original process, account and route on wake.
    fn current(&self) -> bool {
        !self.withdrawn.is_cancelled()
            && lock(&self.owner)
                .as_ref()
                .is_some_and(|owner| (owner.current)())
    }

    /// The caller left while the pipe could still be blocked.
    pub(crate) fn withdraw(&self) {
        self.withdrawn.cancel();
    }

    /// Wake the pending pipe write on withdrawal.
    pub(crate) async fn withdrawn(&self) {
        if let Some(opening) = &self.opening {
            tokio::select! {
                () = self.withdrawn.cancelled() => {},
                () = opening.withdrawn() => {},
            }
        } else {
            self.withdrawn.cancelled().await;
        }
    }

    /// Only the writer can now tell whether any input left.
    pub(crate) fn queued(&self) {
        if let Some(dispatch) = lock(&self.owner)
            .as_ref()
            .and_then(|owner| owner.dispatch.as_ref())
        {
            dispatch.queued();
        }
    }

    /// Settle the stream and release only an input that definitely never left.
    pub(crate) fn finish(&self, result: Result<(), ClaudeWriteDelivery>) {
        let owner = lock(&self.owner).take();
        let Some(owner) = owner else { return };
        let submitted = result != Err(ClaudeWriteDelivery::Unsent);
        if !submitted && let Some(dispatch) = owner.dispatch.as_ref() {
            dispatch.refused();
        }
        (owner.settle)(submitted);
    }
}

/// The user message for one piece of provider-bound text, its words unchanged, followed by its
/// files' blocks in staging order; a message of files alone carries no words block. Only text the
/// daemon composed to tell the agent what happened is marked composed: the person's text and a
/// command the daemon sends for Claude Code to run stay unmarked, since the mark expands no
/// `@path` and stops a command from running.
pub(crate) fn compose_claude_user_frame(
    outbound_text: &OutboundText,
    message_uuid: String,
    attachment_blocks: Vec<ClaudeUserContentBlock>,
) -> ClaudeUserFrame {
    let content = if attachment_blocks.is_empty() {
        ClaudeUserContent::Text(outbound_text.text.clone())
    } else {
        let mut blocks = Vec::with_capacity(attachment_blocks.len() + 1);
        if !is_blank(&outbound_text.text) {
            blocks.push(ClaudeUserContentBlock::Text {
                text: outbound_text.text.clone(),
            });
        }
        blocks.extend(attachment_blocks);
        ClaudeUserContent::Blocks(blocks)
    };
    ClaudeUserFrame {
        continuation: None,
        checks: Vec::new(),
        frame_type: ClaudeUserFrameType::User,
        uuid: message_uuid,
        message: ClaudeUserMessage {
            role: ClaudeUserFrameType::User,
            content,
        },
        client_composed: (outbound_text.origin == OutboundTextOrigin::SystemNarration)
            .then_some(true),
        priority: None,
        origin: (outbound_text.origin == OutboundTextOrigin::HumanText)
            .then_some(ClaudeMessageOrigin::Human),
    }
}

/// The `session.message.resetRefused` refusal of a message that would reset the session, which
/// is never reset in place.
pub(crate) fn reset_refusal() -> DomainError {
    DomainError::new(
        CLAUDE_RESET_REFUSAL_SENTENCE,
        RefusalCode::SessionMessageResetRefused,
    )
}
