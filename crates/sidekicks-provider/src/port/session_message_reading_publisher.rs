//! Where a driver reports what became of a message between sessions, as the provider tells it:
//! a held, let-in, refused, given-back, undelivered, answered or failed message, a peer message a
//! hosted session took in, and a message another session sent to the daemon's own address. The
//! provider's ids are untrusted, so each is kept as the provider wrote it. A reading made before
//! the publisher is registered is dropped.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;

use crate::driver::contract::error::DriverError;
use crate::driver::session_messages::SessionMessageDelivery;

/// Where the lead can accept context without starting another turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryBoundary {
    /// A new message can also take workflow results posted to the session.
    Prompt,
    /// A running turn may collect send receipts but never consume a posted workflow result.
    Tool,
}

/// One physical input, after the driver selected its actual conversation.
pub struct NoteSubmission {
    /// Whether this input can take a workflow post.
    pub boundary: DeliveryBoundary,
    /// Driver submitting the notes.
    pub provider: ProviderId,
    /// The original native thread or conversation.
    pub conversation: String,
    /// The exact input or hook request being answered.
    pub input: String,
    /// Bytes left for the escaped text inside its JSON string.
    pub available_bytes: usize,
    /// The original conversation's receipts, if the driver can read them.
    pub receipts: Option<Arc<dyn NoteReceipts>>,
}

/// The input and its exact note text, without keeping a second copy of the text.
pub struct NoteProof {
    /// The client id on the input.
    pub input: String,
    /// Fingerprint of the notes submitted with it.
    pub digest: String,
}

impl NoteProof {
    /// Hash the unescaped text block as the driver sends and reads it.
    pub fn digest(text: &str) -> String {
        blake3::hash(text.as_bytes()).to_hex().to_string()
    }
}

/// How a provider settled one batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteReceipt {
    /// The provider took this input.
    Accepted,
    /// The provider refused the input or no part of it left the driver.
    Refused,
    /// Keep the claim until its original input can be verified.
    Unconfirmed,
}

/// The history reader for the conversation receiving the next prompt.
pub trait NoteReceipts: Send + Sync {
    /// Check the original inputs in order. Fails if native history is unavailable.
    fn check<'a>(
        &'a self,
        conversation: &'a str,
        notes: Vec<NoteProof>,
    ) -> BoxFuture<'a, Result<Vec<NoteReceipt>, DriverError>>;
}

/// A later provider echo or hook refusal can settle an input after its write guard drops.
pub type NoteEcho = Box<dyn FnOnce(NoteReceipt) -> BoxFuture<'static, ()> + Send>;

/// Outstanding delivery results reserved on disk for one specific input.
pub struct DeliveryNotes<'a> {
    /// The result words and any posted files, in delivery order.
    pub text: String,
    /// Where a prompt hook or live provider echo reports a later decision.
    pub echo: Option<NoteEcho>,
    /// Settle this submission only. A failed receipt is a storage error.
    pub settle: Box<dyn FnOnce(NoteReceipt) -> BoxFuture<'a, Result<(), DriverError>> + Send + 'a>,
}

/// One thing the provider told of a message between sessions, each message named by the id the
/// provider gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionMessageReading {
    /// The receiver holds the message until its person lets it in.
    Held {
        /// The message's id.
        message_id: String,
    },
    /// A held message the receiver let in, one a terminal session's transcript shows it took, or
    /// one a provider with no stream of arrivals echoed into the receiving conversation; a message
    /// a hosted session's stream shows it took reads as its `Arrived`, never as this.
    Delivered {
        /// The message's id.
        message_id: String,
        /// The terminal turn it opened, absent for an absorbed message or a receipt alone.
        turn_record: Option<String>,
    },
    /// An exact terminal item without proof of which message opened its turn.
    OpeningUnconfirmed {
        /// The message's id.
        message_id: String,
        /// Keep this turn for later verification without claiming its answer.
        turn_record: String,
    },
    /// The receiver, or a guard on the way, refused the message.
    Refused {
        /// The message's id.
        message_id: String,
        /// The provider's sentence about the refusal, where it sent one.
        reason: Option<String>,
        /// For a drop, the token naming the guard that dropped it, such as `hop-runaway`.
        drop_reason: Option<String>,
    },
    /// The receiver's turn stopped, for a pause or a retry, before it took the message, which went
    /// unsent; the daemon holds it to deliver again.
    GivenBack {
        /// The message's id.
        message_id: String,
    },
    /// The message ended without reaching its receiver, such as a hold that expired.
    NotDelivered {
        /// The message's id.
        message_id: String,
    },
    /// The turn the message started ended, with the receiver's answer;
    /// several messages merged into one turn each read as this, naming the same turn.
    Answered {
        /// The message's id.
        message_id: String,
        /// The hosted run id or the provider's terminal turn id, shared by all the messages
        /// the turn answers so its answer is delivered once.
        turn_record: String,
        /// The text of the turn's last reply; `None` where it held no text.
        answer: Option<String>,
    },
    /// The turn the message started failed; a failed turn's partial reply
    /// is never its answer.
    Failed {
        /// The message's id.
        message_id: String,
        /// The turn that failed, shared by every message it took as one prompt.
        turn_record: String,
        /// The provider's own notice of the failure, which a wait reads as `<name> failed ·
        /// <notice>`.
        notice: String,
    },
    /// The terminal session the message started a turn in went out of reach before the turn's
    /// end could be read, and its provider's service stayed away past its reconnect window.
    NotReachable {
        /// The message's id.
        message_id: String,
        /// The line that tells how to reach it again, such as `Reopen it in a terminal: codex
        /// resume <thread id>`.
        reopen: String,
    },
    /// A hosted session took in a message another session sent.
    Arrived(SessionMessageArrival),
    /// A session sent a message to the daemon's own address.
    FarReply(SessionInboxMessage),
}

/// A message a hosted session took in from another session, as its stream shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessageArrival {
    /// The session that took the message in.
    pub session_id: SessionId,
    /// The run holding the session's turn as it arrived; `None` for a message replayed while no
    /// run held the turn, which the next turn starts with.
    pub run_id: Option<RunId>,
    /// The id the message arrived under, the daemon's own id for a message it sent.
    pub message_id: String,
    /// The id the sender gave the message; a merged arrival of several carries its first one's.
    pub sender_message_id: Option<String>,
    /// The sender's address.
    pub from: String,
    /// The sender's session id, where the provider names it.
    pub from_session: Option<String>,
    /// The sender's name, where it has one.
    pub from_name: Option<String>,
    /// The ids of the sessions the message passed through, oldest first.
    pub hop_chain: Vec<String>,
    /// The sending process's id, as the operating system verified it.
    pub sender_process_id: Option<u32>,
    /// The receiver's readable files, in the order they accompanied the message.
    pub attachments: Vec<FilesystemPath>,
    /// The message's text, where the provider sent it.
    pub body: Option<String>,
    /// Whether the message starts its turn rather than joining one already under way.
    pub is_turn_start: bool,
    /// A numbered turn opened by verified session messages alone. A mixed opening can still
    /// receive a reply without granting a peer permission to interrupt the person's work.
    pub peer_turn_number: Option<sidekicks_contracts::wire::integer::SafeInt<1>>,
}

/// A peer frame at a hosted address or at the daemon's own address. All fields are claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInboxMessage {
    /// The address the sending session declared.
    pub from: String,
    /// The message's own id.
    pub message_id: String,
    /// The message's text.
    pub body: String,
    /// The ids of the sessions the message passed through, oldest first.
    pub hop_chain: Vec<String>,
    /// The sending session's name, where it has one.
    pub from_name: Option<String>,
}

/// How the inbox listener finishes a frame once the current lead is known.
pub enum SessionInboxRoute {
    /// The receiving provider takes the original stream on its own transport.
    Forward,
    /// The daemon consumed the frame. The listener may read the next one.
    Consumed,
}

/// The destination actually opened by the driver. Its native handle stays process-local.
pub struct WebhookHandoff {
    /// The original hosted conversation.
    pub session_id: SessionId,
    /// The sender authorized for this session.
    pub subscription_id: sidekicks_contracts::session::messaging::SessionWebhookId,
    /// The specific admitted delivery.
    pub message_id: sidekicks_contracts::run::queue::QueueItemId,
    /// The actual recipient account.
    pub account_id: sidekicks_contracts::provider::account::record::ProviderAccountId,
    /// The conversation selected on that account.
    pub native: String,
}

/// The driver's port for reporting a delivery and collecting the sender's pending notes.
pub trait SessionMessageReadingPublisher: Send + Sync {
    /// Reload a held reminder at the point of delivery. A retired send has no body.
    /// Fails if the durable receipt cannot be read.
    fn held_reminder(
        &self,
        session_id: SessionId,
        id: QueueItemId,
    ) -> BoxFuture<'_, Result<Option<SessionMessageDelivery>, DriverError>>;

    /// Check the actual account and conversation immediately before handing over external data.
    /// Fails when the current subscription or its destination cannot be read.
    fn verify_webhook(&self, handoff: WebhookHandoff) -> BoxFuture<'_, Result<bool, DriverError>>;

    /// Route a frame to a hosted session. Only a native receiver can take a non-message frame.
    /// Fails if the receiver cannot be resolved or the provider cannot accept the message.
    fn route_inbox(
        &self,
        session_id: SessionId,
        message: Option<SessionInboxMessage>,
    ) -> BoxFuture<'_, Result<SessionInboxRoute, DriverError>>;

    /// Whether this session has delivery results to collect at its next boundary.
    fn has_notes(&self, session_id: SessionId, boundary: DeliveryBoundary) -> bool;

    /// Claim this session's pending results, failing if they cannot be read.
    fn take_notes(
        &self,
        session_id: SessionId,
        submission: NoteSubmission,
    ) -> BoxFuture<'_, Result<Option<DeliveryNotes<'_>>, DriverError>>;

    /// Take one reading without blocking the provider's stream.
    fn publish(&self, reading: SessionMessageReading);
}
