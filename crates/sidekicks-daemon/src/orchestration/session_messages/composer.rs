//! A person's addressed message goes through the receiving provider's inbox. Its idempotency
//! key doubles as the delivery id, so a retry can find the committed send before copying files.

use rusqlite::{Connection, OptionalExtension as _};
use sidekicks_agent::tools::session::send::SessionSendResult;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::queue::{
    AgentQueueItemCreateRequest, AgentQueueItemCreateResponse, QueueItemId,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::session_messages::{
    SessionMessageSender, SessionMessageSent, SessionMessageTarget,
};
use sidekicks_queue::service::RunQueue;
use sidekicks_session::directory::lookups::DISPLAY_TITLE;
use sidekicks_session::messaging::paused_queue::MessageSource;
use sidekicks_session::messaging::receipts::{self, Destination};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::SessionMessageService;
use super::send::{SessionMessageSend, SessionSendAnswer, SessionSendError};
use super::states::SendContext;

impl SessionMessageService {
    /// Under the submission hold, match both endpoints and the exact request before reading
    /// the outcome. Missing evidence for a committed submission cannot authorize a new send.
    pub(crate) async fn composed_receipt(
        &self,
        request: &AgentQueueItemCreateRequest,
        target: SessionId,
        queue_item_id: QueueItemId,
        digest: &str,
    ) -> Result<Option<(WireInstant, SessionMessageSent)>, HandlerError> {
        let sender = request.session_id;
        let Some(saved) = self
            .local_submission(queue_item_id, sender, digest)
            .await
            .map_err(send_error)?
        else {
            return Ok(None);
        };
        if saved.target != Some(target) || !saved.admitted {
            return Err(refused(
                "This message ID already belongs to another delivery.".into(),
            ));
        }
        self.receipt(
            queue_item_id,
            &SessionMessageSender::Person(sender),
            &SessionMessageTarget::Hosted(target),
            MessageSource::Hosted(sender),
        )
        .await
        .map_err(send_error)?
        .and_then(|prior| prior.recorded)
        .map(Some)
        .ok_or_else(|| refused("The original delivery could not be confirmed.".into()))
    }

    /// Send under the submission hold or refuse with the cause so the composer can restore it.
    pub(crate) async fn send_composed(
        &self,
        request: AgentQueueItemCreateRequest,
        queue_item_id: QueueItemId,
        device_id: DeviceId,
        queue: &RunQueue,
    ) -> Result<AgentQueueItemCreateResponse, HandlerError> {
        let sender = request.session_id;
        let recipient = request.to.as_ref().ok_or_else(recipient_changed)?;
        let target = recipient.session_id;
        if request.retry_turn.is_some() || request.replaces_queue_item_id.is_some() {
            return Err(refused(
                "Retry the turn in its original session.".to_owned(),
            ));
        }
        let digest = RunQueue::addressed_digest(&request, &device_id);
        let prior = self
            .composed_receipt(&request, target, queue_item_id, digest.as_str())
            .await?;
        let (created_at, result) = if let Some(saved) = prior {
            saved
        } else {
            queue.refuse_unchangeable(sender).await?;
            if sender == target {
                return Err(refused(
                    "Address the message to another session.".to_owned(),
                ));
            }
            if request.first_send.is_some() {
                return Err(refused(
                    "A draft's first send must address its own session.".to_owned(),
                ));
            }
            let listing = self
                .directory
                .read_entries()
                .await
                .map_err(SessionSendError::from)
                .map_err(send_error)?;
            let entry = listing
                .entries
                .iter()
                .find(|entry| entry.has_record && entry.id == target.text().as_str())
                .filter(|entry| entry.recipient().is_some() && !entry.identifies(&sender))
                .ok_or_else(recipient_changed)?;
            queue.check_mentions(&request.mentions).await?;
            let (sender_name, target_name) = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, SessionSendError>((
                        live_name(reader, sender)?,
                        live_name(reader, target)?,
                    ))
                })
                .await
                .map_err(send_error)?;
            let ids = request.attachments.map_or_else(Vec::new, |files| files.0);
            let context = SendContext {
                source: MessageSource::Hosted(sender),
                target_session_id: target,
                sender_name,
                target_name,
                selected_conversation: entry.reference(),
                is_terminal_target: entry.origin.is_typed_in_terminal(),
                terminal_receiver: entry.terminal_receiver(),
                run_id: None,
                tool_call_id: None,
                waiting: false,
                composer_mentions: Some(
                    request
                        .mentions
                        .into_iter()
                        .map(|mention| mention.session_id)
                        .collect(),
                ),
                composer_attachments: ids,
            };
            let body = addressed_body(
                request.content.as_str(),
                recipient.text.as_str(),
                &context.target_name,
                target,
            )?;
            if body.is_empty() && context.composer_attachments.is_empty() {
                return Err(refused("Write a message or attach a file.".to_owned()));
            }
            let send = SessionMessageSend {
                context,
                message_id: queue_item_id,
                claim: receipts::claim(
                    queue_item_id,
                    sender,
                    digest.as_str(),
                    Destination::Send(target),
                ),
                sender_level: self.level(sender).await.map_err(send_error)?,
                body: body.to_owned(),
                files: Vec::new(),
            };
            match self.send(send, None).await.map_err(send_error)? {
                SessionSendAnswer::NotSent(reason)
                | SessionSendAnswer::State {
                    result: SessionSendResult::Refused { reason, .. },
                    ..
                } => return Err(refused(reason)),
                SessionSendAnswer::State {
                    result: SessionSendResult::NotDelivered { reason, .. },
                    ..
                } => {
                    return Err(refused(
                        reason.unwrap_or_else(|| "Not delivered".to_owned()),
                    ));
                }
                SessionSendAnswer::State {
                    created_at,
                    result: SessionSendResult::Queued { .. },
                } => (created_at, SessionMessageSent::Queued),
                SessionSendAnswer::State { created_at, .. } => {
                    (created_at, SessionMessageSent::Sent)
                }
            }
        };
        Ok(match result {
            SessionMessageSent::Refused { words } => return Err(refused(words)),
            SessionMessageSent::Queued => AgentQueueItemCreateResponse::Queued {
                queue_item_id,
                created_at,
                handed_back_reason: None,
                not_delivered_reason: None,
            },
            SessionMessageSent::Sent => AgentQueueItemCreateResponse::Admitted {
                queue_item_id,
                created_at,
                handed_back_reason: None,
                not_delivered_reason: None,
            },
        })
    }
}

// Compare the entire selected token before copying files. A shorter current title must
// never consume just the first word of the old address.
fn addressed_body<'a>(
    content: &'a str,
    token: &str,
    title: &str,
    target: SessionId,
) -> Result<&'a str, HandlerError> {
    let bare = title.trim_start_matches('@');
    let prefix = if bare.starts_with("./") || bare.starts_with("\"./") {
        "@@"
    } else {
        "@"
    };
    let name = format!("{prefix}{title}");
    let tail = content.strip_prefix(token).ok_or_else(recipient_changed)?;
    let suffix = tail.strip_prefix(" · ").and_then(|words| {
        let id = words
            .split_whitespace()
            .next()?
            .trim_end_matches([',', ';', ':', '!', '?', ')', '.']);
        SessionId::new(id).ok()
    });
    if (token != name && token != format!("{name} · {target}"))
        || (token == name && suffix.is_some())
        || !(tail.is_empty()
            || tail.starts_with(char::is_whitespace)
            || tail.starts_with([',', ';', ':', '!', '?', ')'])
            || tail
                .strip_prefix('.')
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace)))
    {
        return Err(recipient_changed());
    }
    Ok(tail.trim_start())
}

fn recipient_changed() -> HandlerError {
    let words = "Choose the receiving session again";
    DomainError::new(words, RefusalCode::SessionChangeRefused)
        .with_detail(serde_json::json!({ "fallbackAction": words }))
        .into()
}

// Read only the two hosted sessions. Terminal discovery would probe every running provider
// on each press and cannot contribute an entry to the composer.
fn live_name(reader: &Connection, session: SessionId) -> Result<String, SessionSendError> {
    let query = format!(
        "SELECT {} FROM sessions WHERE id = ?1 AND state = ?2",
        *DISPLAY_TITLE
    );
    reader
        .prepare_cached(&query)?
        .query_row(
            [session.text().as_str(), <&str>::from(SessionState::Active)],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| session_not_found(&session).into())
}

fn refused(reason: String) -> HandlerError {
    DomainError::new(reason, RefusalCode::SessionChangeRefused).into()
}

fn send_error(error: SessionSendError) -> HandlerError {
    match error {
        SessionSendError::Denied => refused(error.to_string()),
        SessionSendError::Refused(reason) => refused(reason),
        SessionSendError::Provider(error) => error.into(),
        SessionSendError::Staging(error) => error,
        SessionSendError::Internal(error) => HandlerError::Internal(error),
        other @ (SessionSendError::Directory(_)
        | SessionSendError::Driver(_)
        | SessionSendError::Messaging(_)
        | SessionSendError::Event(_)
        | SessionSendError::Draft(_)
        | SessionSendError::Query(_)
        | SessionSendError::Read(_)) => HandlerError::Internal(Box::new(other)),
    }
}
