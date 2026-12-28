//! A message the daemon delivers into a Claude Code session, written as one frame to the session's
//! inbox from the daemon's own: the frame's `uuid` and `msg_id` are both the daemon's message id,
//! and its `<cross-session-message>` element is written exactly as Claude Code writes one, since
//! Claude Code parses an element only when it would write the same text back, and its own loop
//! guard reads the chain only from a parsed element. A session the daemon hosts is written to at
//! its own inbox, which wakes it where it sleeps; a session the person runs in a terminal also has
//! its reply awaited from before the write and is asked for an idle notice after it.

use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_platforms::{LocalSocketStream, ProcessRecord, connect_socket, read_peer_process};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::{
    EventGrant, PERSON_CLOCK_TIME_FORMAT, SessionMessageDelivery, SessionMessageKind,
    SessionMessageSender, SessionMessageSent, SessionMessageTarget, message_with_files,
    no_session_named, request_update_text,
};
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::mutex_lock::lock;
use tokio::io::AsyncWriteExt as _;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory as _};
use uuid::Uuid;

use crate::inbox::forward::SOCKET_ADDRESS_PREFIX;
use crate::inbox::held_wait::compose_claude_wait_end_text;
use crate::inbox::listener::ClaudeSessionInboxes;
use crate::inbox::receipts::{ELEMENT_CLOSING, ELEMENT_OPENING, HOP_CHAIN_SEPARATOR};
use crate::lifecycle::ClaudeDriver;
use crate::live_sessions::TerminalSession;
use crate::run::start::{ClaudeDaemonTurnOpening, ClaudeRunStart};
use crate::session::conversation_file::peer_replies::{ClaudePeerReplies, ClaudePeerReplyWait};
use crate::session::permissions::hold_claude_permission_sends;
use crate::session::state::LiveClaudeSession;

/// The frame version Claude Code's own sender writes.
const FRAME_VERSION: u8 = 1;

/// The priority Claude Code's own sender gives a message: taken at the receiver's next chance.
const FRAME_PRIORITY: &str = "next";

/// The control action that asks a session for one notice when it next goes idle.
const IDLE_NOTICE_REQUEST_ACTION: &str = "notify_when_idle";

/// The longest sender name Claude Code keeps, in characters, before its ellipsis.
const SENDER_NAME_MAX_CHARACTERS: usize = 64;

/// A message the daemon delivers into a Claude Code session.
pub(crate) struct ClaudePeerMessage<'a> {
    /// The daemon's id for the message, minted as a UUID: a record joins its turn only when its
    /// `uuid` parses as one, and the stream's peer reader keys the arrival on it.
    pub(crate) message_id: Uuid,
    /// A known session or an outside peer.
    pub(crate) sender: &'a SessionMessageSender,
    /// The sending session's name.
    pub(crate) sender_name: &'a str,
    /// The sending session's permission level, which tells the receiver whether the sender
    /// bypasses permission prompts.
    pub(crate) sender_level: PermissionLevel,
    /// The reply chain the message carries on, as received; empty where no chain reached it.
    pub(crate) hop_chain: &'a [String],
    /// The message's words.
    pub(crate) body: &'a str,
}

/// The session a message is written to.
pub(crate) enum ClaudeInboxReceiver<'a> {
    /// A session the daemon hosts, at its inbox, which passes the frame to its live process.
    Hosted {
        /// The session's inbox.
        inbox: &'a Path,
        /// Delivery checks the same process after the connection opens.
        start: &'a ClaudeRunStart,
        /// The live receiver when delivery began.
        live: &'a Arc<LiveClaudeSession>,
        /// The original request still owns the turn when the socket becomes writable.
        watch: Option<&'a (dyn Fn() -> bool + Sync)>,
    },
    /// A session the person runs in a terminal, as the live-session registry names it.
    Terminal(&'a TerminalSession),
}

/// A message written whole to its receiver's inbox: sent, which says nothing of its delivery.
pub(crate) struct ClaudeInboxSent {
    /// The wait for a terminal receiver's reply, which settles at its idle notice and stops
    /// awaiting the reply when dropped; `None` for a hosted receiver, whose stream shows it.
    pub(crate) reply_wait: Option<ClaudePeerReplyWait>,
}

/// Why a message did not reach its receiver's inbox whole.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeInboxDeliveryError {
    /// The terminal receiver is gone: the registry no longer lists it, or its row names no
    /// inbox.
    #[error("the terminal session is gone")]
    Gone,
    /// The receiver's reply could not be awaited, so nothing was written.
    #[error("the session's reply could not be awaited: {0}")]
    ReplyUnawaited(#[source] io::Error),
    /// The inbox refused the connection or the write, in the system's words.
    #[error("{0}")]
    Refused(#[from] io::Error),
    /// The completed frame may already have reached the receiver.
    #[error("The message may have reached the session, but its delivery could not be confirmed.")]
    Unconfirmed(#[source] io::Error),
}

impl ClaudeInboxDeliveryError {
    /// The complete frame left the sender. The original id still owns any late receipt.
    pub(crate) fn into_driver(self) -> DriverError {
        match self {
            Self::Unconfirmed(_) => crate::run::prompts::unanswered_message(self),
            Self::Gone | Self::ReplyUnawaited(_) | Self::Refused(_) => {
                DriverError::Internal(Box::new(self))
            }
        }
    }
}

/// Delivers `delivery`, another session's message, into a Claude Code session from the daemon's
/// inbox: a hosted session's to its own inbox, after the relaunch its process owes
/// where it is due, a terminal session's to the socket its registry file names, found in the
/// registry the driver verifies, its reply kept awaited until its idle notice.
/// Answers `Refused` with the no-session words where a terminal receiver is gone and with the
/// system's words where its inbox refused the frame. Fails as the
/// relaunch or the registry folders' read fails, and as the reply's wait fails.
pub(crate) async fn deliver_claude_session_message(
    inboxes: &Arc<ClaudeSessionInboxes>,
    start: &ClaudeRunStart,
    driver: &ClaudeDriver,
    delivery: &SessionMessageDelivery,
) -> Result<SessionMessageSent, DriverError> {
    let terminal = match &delivery.target {
        SessionMessageTarget::Hosted(_) | SessionMessageTarget::Caller { .. } => None,
        SessionMessageTarget::Terminal(reference) => driver.terminal_receiver(reference).await?,
    };
    let mut attachments = Cow::Borrowed(delivery.attachments.as_slice());
    if let Some(guest) = terminal.as_ref().and_then(|session| session.guest.as_ref()) {
        guest
            .home
            .terminal_attachments(&driver.sources.data_folder, attachments.to_mut())
            .map_err(crate::lifecycle::internal)?;
    }
    let (body, sender_level, hop_chain) = match &delivery.kind {
        SessionMessageKind::Message {
            body,
            sender_level,
            hop_chain,
        } => (
            message_with_files(body, &attachments),
            *sender_level,
            hop_chain.as_slice(),
        ),
        SessionMessageKind::Answer { body } | SessionMessageKind::TaskResult { body } => {
            (Cow::Borrowed(body.as_str()), PermissionLevel::Ask, &[][..])
        }
        SessionMessageKind::Webhook(event) => (
            Cow::Owned(sidekicks_provider::driver::session_messages::webhook_text(
                &delivery.sender_name,
                event,
            )),
            PermissionLevel::Ask,
            &[][..],
        ),
        SessionMessageKind::RequestUpdate { request, body, .. } => (
            Cow::Owned(request_update_text(request, body)),
            PermissionLevel::Ask,
            &[][..],
        ),
        SessionMessageKind::WakeUp(end) => (
            Cow::Owned(compose_claude_wait_end_text(&delivery.sender_name, end)),
            PermissionLevel::Ask,
            &[][..],
        ),
        SessionMessageKind::Reminder {
            set_at,
            due_at,
            note,
        } => (
            Cow::Owned(format!(
                "The reminder you set at {} for {} is due:\n{note}",
                set_at.strftime(PERSON_CLOCK_TIME_FORMAT),
                due_at.strftime(PERSON_CLOCK_TIME_FORMAT)
            )),
            PermissionLevel::Ask,
            &[][..],
        ),
    };
    let message = ClaudePeerMessage {
        message_id: Uuid::from(delivery.message_id),
        sender: &delivery.sender,
        sender_name: &delivery.sender_name,
        sender_level,
        hop_chain,
        body: &body,
    };
    let peer_replies = inboxes.peer_replies();
    let written = match &delivery.target {
        // Claude backgrounds its own calls. A daemon task for another provider
        // must wait for its original caller and cannot use this session's inbox.
        SessionMessageTarget::Caller { .. } => return Ok(SessionMessageSent::Queued),
        SessionMessageTarget::Hosted(session_id) => {
            let daemon_inbox = inboxes
                .bind_daemon_inbox()
                .await
                .map_err(crate::lifecycle::internal)?;
            let inbox = match inboxes.bind_native(*session_id).await {
                Ok(address) => address,
                Err(error) => {
                    return Ok(SessionMessageSent::Refused {
                        words: error.to_string(),
                    });
                }
            };
            // A message into an idle session starts Claude Code's own turn, so the relaunch its
            // process owes goes first where it is due.
            start.wake_if_asleep(*session_id).await?;
            start
                .restarts
                .relaunch_owed_before_turn(*session_id)
                .await?;
            let run_id = start
                .routes
                .lead_run_on(*session_id)
                .map(|lead| lead.run_id);
            let event = match &delivery.sender {
                SessionMessageSender::Event(id) => {
                    if run_id.is_some() {
                        return Ok(SessionMessageSent::Queued);
                    }
                    Some((*id, delivery.message_id))
                }
                SessionMessageSender::Session(_)
                | SessionMessageSender::Person(_)
                | SessionMessageSender::External { .. } => None,
            };
            inboxes.hosted.sending(*session_id, delivery);
            // External events require an idle admission even on a live process. The daemon
            // owns the only copy waiting behind an active turn.
            let Some(live) = start
                .slots
                .live_session(*session_id)
                .filter(|_| event.is_none())
            else {
                let from = format!("{SOCKET_ADDRESS_PREFIX}{}", daemon_inbox.as_str());
                let opening = ClaudeDaemonTurnOpening::Peer {
                    inbox: PathBuf::from(inbox.as_str()),
                    frame: compose_message_frame(&from, &message),
                    event,
                };
                start
                    .start_daemon_turn(*session_id, opening)
                    .await
                    .inspect_err(|error| {
                        if !matches!(error, DriverError::Unanswered(_)) {
                            inboxes.hosted.forget(&delivery.message_id.to_string());
                        }
                    })?;
                return Ok(SessionMessageSent::Sent);
            };
            let receiver = ClaudeInboxReceiver::Hosted {
                inbox: Path::new(inbox.as_str()),
                start,
                live: &live,
                watch: None,
            };
            deliver_claude_peer_message(daemon_inbox.as_str(), peer_replies, receiver, &message)
                .await
                .inspect_err(|error| {
                    if !matches!(error, ClaudeInboxDeliveryError::Unconfirmed(_)) {
                        inboxes.hosted.forget(&delivery.message_id.to_string());
                    }
                })
        }
        SessionMessageTarget::Terminal(_) => match terminal {
            Some(session) => {
                let daemon_inbox = inboxes
                    .receipt_address(session.guest.as_ref().map(|guest| &guest.home.place))
                    .await
                    .map_err(crate::lifecycle::internal)?;
                let receiver = ClaudeInboxReceiver::Terminal(&session);
                deliver_claude_peer_message(daemon_inbox.as_str(), peer_replies, receiver, &message)
                    .await
            }
            None => Err(ClaudeInboxDeliveryError::Gone),
        },
    };
    match written {
        Ok(ClaudeInboxSent { reply_wait }) => {
            if let Some(reply_wait) = reply_wait {
                peer_replies.keep_until_idle(reply_wait);
            }
            Ok(SessionMessageSent::Sent)
        }
        // A session that is gone is named as no session, in the words a lookup uses, by the id
        // the message was sent to.
        Err(ClaudeInboxDeliveryError::Gone) => Ok(SessionMessageSent::Refused {
            words: no_session_named(&match &delivery.target {
                SessionMessageTarget::Hosted(session_id)
                | SessionMessageTarget::Caller { session_id, .. } => session_id.to_string(),
                SessionMessageTarget::Terminal(provider_session_id) => provider_session_id.clone(),
            }),
        }),
        Err(refusal @ ClaudeInboxDeliveryError::Refused(_)) => Ok(SessionMessageSent::Refused {
            words: refusal.to_string(),
        }),
        Err(error) => Err(error.into_driver()),
    }
}

/// Writes `message` to `receiver`'s inbox from `daemon_inbox`, the daemon's own. A terminal
/// receiver's reply is awaited in `peer_replies` before the message is written, and its idle
/// notice asked for after it under a fresh id. Answers sent, never delivered; fails as
/// [`ClaudeInboxDeliveryError`] says.
pub(crate) async fn deliver_claude_peer_message(
    daemon_inbox: &str,
    peer_replies: &Arc<ClaudePeerReplies>,
    receiver: ClaudeInboxReceiver<'_>,
    message: &ClaudePeerMessage<'_>,
) -> Result<ClaudeInboxSent, ClaudeInboxDeliveryError> {
    let from = format!("{SOCKET_ADDRESS_PREFIX}{daemon_inbox}");
    let frame = compose_message_frame(&from, message);
    match receiver {
        ClaudeInboxReceiver::Hosted { start, live, .. } => {
            let _hold = hold_claude_permission_sends(live.session_id).await;
            if let Some(stream) = start.streams.get(live.session_id) {
                stream
                    .prepare_speed_send(live)
                    .await
                    .map_err(|error| ClaudeInboxDeliveryError::Refused(io::Error::other(error)))?;
            }
            let level = lock(&live.settings)
                .execution_posture
                .as_ref()
                .map(ExecutionPosture::permission_level);
            let Some(level) = level else {
                return Err(ClaudeInboxDeliveryError::Refused(
                    io::ErrorKind::PermissionDenied.into(),
                ));
            };
            if !ClaudeRunStart::allows_frame(live, level).await {
                return Err(ClaudeInboxDeliveryError::Refused(
                    io::ErrorKind::PermissionDenied.into(),
                ));
            }
            write_frame(&receiver, &frame).await?;
            Ok(ClaudeInboxSent { reply_wait: None })
        }
        ClaudeInboxReceiver::Terminal(session) => {
            if session.session.socket.is_none() {
                return Err(ClaudeInboxDeliveryError::Gone);
            }
            let notice_id = mint_uuid_v7();
            let reply_wait = peer_replies
                .await_reply(
                    &session.session,
                    session.guest.as_ref(),
                    message.message_id.to_string(),
                    notice_id.to_string(),
                )
                .await
                .map_err(ClaudeInboxDeliveryError::ReplyUnawaited)?;
            let written = match write_frame(&receiver, &frame).await {
                result @ (Ok(()) | Err(ClaudeInboxDeliveryError::Unconfirmed(_))) => result,
                Err(error) => return Err(error),
            };
            // A lost acknowledgment can still be followed by the exact transcript item.
            if let Err(error) = request_idle_notice(
                session,
                daemon_inbox,
                &notice_id.to_string(),
                message.sender_level,
            )
            .await
            {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "a terminal session's idle notice could not be asked for, so its reply to a \
                     message is not awaited"
                );
                written?;
                return Ok(ClaudeInboxSent { reply_wait: None });
            }
            if let Err(error) = written {
                peer_replies.keep_until_idle(reply_wait);
                return Err(error);
            }
            Ok(ClaudeInboxSent {
                reply_wait: Some(reply_wait),
            })
        }
    }
}

/// Requests the next idle transition, including a receiver already idle when the request arrives.
pub(crate) async fn request_idle_notice(
    session: &TerminalSession,
    daemon_inbox: &str,
    notice_id: &str,
    level: PermissionLevel,
) -> Result<(), ClaudeInboxDeliveryError> {
    let request = json!({
        "msgV": FRAME_VERSION,
        "type": "control",
        "action": IDLE_NOTICE_REQUEST_ACTION,
        "msg_id": notice_id,
        "from": format!("{SOCKET_ADDRESS_PREFIX}{daemon_inbox}"),
        "from_mode": sender_mode(level),
    });
    write_frame(&ClaudeInboxReceiver::Terminal(session), &request).await
}

// The `user` frame carrying `message` from `from`, under the daemon's id as both its `uuid` and
// its `msg_id`.
fn compose_message_frame(from: &str, message: &ClaudePeerMessage<'_>) -> Value {
    let message_id = message.message_id.to_string();
    json!({
        "msgV": FRAME_VERSION,
        "type": "user",
        "uuid": message_id,
        "msg_id": message_id,
        "message": {"role": "user", "content": compose_message_element(from, message)},
        "priority": FRAME_PRIORITY,
        "from": from,
    })
}

// The element as Claude Code writes one: `from`, `from-session`, `hop-chain` and `from-name` in
// that order, each left out where empty, then `from-mode`, and the body on lines of its own.
fn compose_message_element(from: &str, message: &ClaudePeerMessage<'_>) -> String {
    let (from, identity) = match message.sender {
        SessionMessageSender::Session(id) | SessionMessageSender::Person(id) => {
            (from, format!(" from-session=\"{id}\""))
        }
        SessionMessageSender::Event(EventGrant::Webhook(_)) => ("webhook", String::new()),
        SessionMessageSender::Event(EventGrant::RequestWatch(_)) => {
            ("request-watch", String::new())
        }
        SessionMessageSender::External { address, .. } => (address.as_str(), String::new()),
    };
    let hop_chain = if message.hop_chain.is_empty() {
        String::new()
    } else {
        format!(
            " hop-chain=\"{}\"",
            message.hop_chain.join(HOP_CHAIN_SEPARATOR)
        )
    };
    let name = compose_sender_name(message.sender_name);
    let from_name = if name.is_empty() {
        String::new()
    } else {
        format!(" from-name=\"{name}\"")
    };
    format!(
        "{ELEMENT_OPENING} from=\"{from}\"{identity}{hop_chain}{from_name} \
         from-mode=\"{}\">\n{}{ELEMENT_CLOSING}",
        sender_mode(message.sender_level),
        message.body
    )
}

// A sender name as Claude Code keeps one: no quote or angle bracket, no control, format,
// line-separator or paragraph-separator character, trimmed, and cut at 64 characters with an
// ellipsis.
fn compose_sender_name(name: &str) -> String {
    let kept: String = name
        .chars()
        .filter(|character| {
            !matches!(character, '"' | '<' | '>')
                && !matches!(
                    character.general_category(),
                    GeneralCategory::Control
                        | GeneralCategory::Format
                        | GeneralCategory::LineSeparator
                        | GeneralCategory::ParagraphSeparator
                )
        })
        .collect();
    let trimmed = kept.trim_matches(is_ecmascript_whitespace);
    if trimmed.chars().count() > SENDER_NAME_MAX_CHARACTERS {
        let cut: String = trimmed.chars().take(SENDER_NAME_MAX_CHARACTERS).collect();
        format!("{cut}\u{2026}")
    } else {
        trimmed.to_owned()
    }
}

// How the sender tells the receiver its permission class: Claude Code holds a message from a
// session that bypasses permission prompts unless the receiver bypasses them too.
fn sender_mode(level: PermissionLevel) -> &'static str {
    match level {
        PermissionLevel::Yolo => "bypass",
        PermissionLevel::Readonly
        | PermissionLevel::Ask
        | PermissionLevel::Reviewed
        | PermissionLevel::Sandboxed => "prompting",
    }
}

/// Writes `frame` as one line on its own connection and closes it.
/// Claude Code writes nothing back on it.
pub(crate) async fn write_frame(
    receiver: &ClaudeInboxReceiver<'_>,
    frame: &Value,
) -> Result<(), ClaudeInboxDeliveryError> {
    let mut line = serde_json::to_vec(frame).expect("a frame serializes");
    line.push(b'\n');
    let mut connection = match receiver {
        ClaudeInboxReceiver::Hosted { inbox, .. } => connect_socket(inbox).await?,
        ClaudeInboxReceiver::Terminal(session) => {
            let socket = session
                .session
                .socket
                .as_deref()
                .ok_or(ClaudeInboxDeliveryError::Gone)?;
            if let Some(guest) = &session.guest {
                return guest.write_frame(socket, &session.process, &line).await;
            }
            connect_terminal(socket, session.process.clone()).await?
        }
    };
    // A full socket may wake after a new permission report. Check until
    // the first byte goes out, then finish the same frame.
    let sent = std::future::poll_fn(|cx| {
        if let ClaudeInboxReceiver::Hosted {
            start, live, watch, ..
        } = receiver
            && (watch.is_some_and(|allowed| !allowed())
                || !start.accepts_frame(live)
                || start
                    .streams
                    .get(live.session_id)
                    .is_some_and(|stream| !stream.allows_speed_send()))
        {
            return std::task::Poll::Ready(Err(io::ErrorKind::PermissionDenied.into()));
        }
        tokio::io::AsyncWrite::poll_write(std::pin::Pin::new(&mut connection), cx, &line)
    })
    .await?;
    if sent == 0 {
        return Err(io::Error::from(io::ErrorKind::WriteZero).into());
    }
    if let Err(error) = connection.write_all(&line[sent..]).await {
        // A partial write cannot give a watched update back to the queue.
        return Err(match receiver {
            ClaudeInboxReceiver::Hosted { watch: Some(_), .. } => {
                ClaudeInboxDeliveryError::Unconfirmed(error)
            }
            ClaudeInboxReceiver::Hosted { watch: None, .. } | ClaudeInboxReceiver::Terminal(_) => {
                error.into()
            }
        });
    }
    connection
        .shutdown()
        .await
        .map_err(ClaudeInboxDeliveryError::Unconfirmed)
}

/// Verify the connected peer before writing a single byte, on the socket's own machine.
pub(super) async fn connect_terminal(
    socket: &Path,
    expected: ProcessRecord,
) -> io::Result<LocalSocketStream> {
    let stream = connect_socket(socket).await?;
    run_on_blocking_thread(move || {
        let peer = read_peer_process(&stream)?.ok_or(io::ErrorKind::NotConnected)?;
        if peer
            .record()?
            .is_none_or(|current| !current.same_process(&expected))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok::<_, io::Error>(stream)
    })
    .await
    .map_err(io::Error::from)
}
