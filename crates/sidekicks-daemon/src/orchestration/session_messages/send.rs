//! Sending one session's message to another: the target resolved by the directory, the named
//! files read all or none and staged as the receiving session's own attachments, and the message
//! handed to the receiving driver, whose `sent` opens the send's entry.
use sidekicks_session::messaging::paused_queue::MessageSource;
use std::path::Path;
use std::sync::Arc;

use sidekicks_agent::tools::session::send::SessionSendResult;
use sidekicks_artifact::staging::StagingSource;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::{
    SessionWorkingFolderDisposition, SessionWorkingFolderUpdateRequest,
};
use sidekicks_contracts::session::draft::{
    SessionAttachmentLimitReason, SessionAttachmentRefusalCause,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::attachments::{ProviderAttachment, compose_attachment_text};
use sidekicks_provider::driver::callback_tool::{CallbackToolStanding, TerminalCaller};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender, SessionMessageSent,
    SessionMessageTarget,
};
use sidekicks_session::messaging::SessionMessagingError;
use sidekicks_session::messaging::paused_queue::read_message_receipt;
use sidekicks_session::working_folder::SessionWorkingFolders;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::SessionMessageService;
use super::states::SendContext;
use crate::orchestration::session_directory::{SessionDirectoryEntry, SessionDirectoryError};

/// A first prompt stays bound to the checkout selected during session creation.
pub(crate) struct FirstCheckout {
    /// Owner of the current workspace and pending move.
    pub(crate) folders: Arc<SessionWorkingFolders>,
    /// The chosen checkout.
    pub(crate) request: SessionWorkingFolderUpdateRequest,
    /// The selected branch, or a detached checkout.
    pub(crate) branch: Option<String>,
    /// The worktree created by a context fork.
    pub(crate) fork_tree: Option<WorktreeId>,
}

impl FirstCheckout {
    /// Check the original folder, branch and worktree under the receiving delivery hold.
    pub(crate) async fn check(&self) -> Result<(), SessionSendError> {
        let disposition = self
            .folders
            .disposition(&self.request, self.branch.as_deref(), self.fork_tree)
            .await
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
        require_checkout(self.request.session_id, disposition)
    }
}

/// The authorization that must survive until a tool message is handed over or queued.
pub(crate) struct ToolSender {
    /// An authenticated terminal registration for this handoff, never a claimed sender label.
    pub(crate) terminal: Option<TerminalCaller>,
    /// A disconnected provider may withdraw only work not yet admitted.
    pub(crate) cancel: AppendCancellation,
    /// Only a new session's first prompt has a checkout to retain.
    pub(crate) checkout: Option<FirstCheckout>,
    /// Committed with this message only after acceptance.
    pub(crate) wait: Option<WriteStatement>,
}

/// An approved message, with paths resolved against the sending session's folder.
#[derive(Clone, Debug)]
pub(crate) struct SessionMessageSend {
    /// The sender and receiver resolved before copying any files.
    pub(crate) context: SendContext,
    /// Stable across retries so a committed message is delivered only once.
    pub(crate) message_id: QueueItemId,
    /// The sender's permission level carried to the receiving driver.
    pub(crate) sender_level: PermissionLevel,
    /// Message text without the composer's addressing prefix.
    pub(crate) body: String,
    /// Files to copy in order before handing off the message.
    pub(crate) files: Vec<FilesystemPath>,
}

/// Why a send failed in the daemon, apart from any answer a model reads.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionSendError {
    /// The directory could not be read.
    #[error(transparent)]
    Directory(#[from] SessionDirectoryError),
    /// A file could not be staged into the receiver, as the staging store's fault reads.
    #[error("a file could not be staged into the receiving session")]
    Staging(#[source] HandlerError),
    /// The receiver's provider has no driver.
    #[error(transparent)]
    Provider(#[from] DomainError),
    /// The receiver's driver failed the delivery.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// The session's message or wait store failed.
    #[error(transparent)]
    Messaging(#[from] SessionMessagingError),
    /// The session log could not commit the update.
    #[error(transparent)]
    Event(#[from] sidekicks_store::events::session::appender::SessionEventAppendError),
    /// The update could not be encoded for the session log.
    #[error(transparent)]
    Draft(#[from] sidekicks_store::events::session::appender::SessionEventDraftError),
    /// SQLite could not read the session or delivery record.
    #[error(transparent)]
    Query(#[from] rusqlite::Error),
    /// The database reader could not run the query.
    #[error(transparent)]
    Read(#[from] DatabaseReadError),
    /// A service needed for the handoff failed.
    #[error(transparent)]
    Internal(#[from] Box<dyn std::error::Error + Send + Sync>),
    /// The original callback was no longer authorized when the action was ready.
    #[error("{}", CallbackToolStanding::REFUSAL)]
    Denied,
    /// The reason delivery was refused, ready to show the caller.
    #[error("{0}")]
    Refused(String),
}

/// A send's answer to the calling tool: the state the message reached, or a refusal text the
/// model reads in place of a state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionSendAnswer {
    /// The message's state, including the original time on replay.
    State {
        /// The time of the first committed event or a terminal handoff.
        created_at: WireInstant,
        /// Where it stands.
        result: SessionSendResult,
    },
    /// Nothing was sent, for the reason the text gives.
    NotSent(String),
}

/// The new session remains available if the branch or folder changed.
pub(crate) fn checkout_changed(session: SessionId) -> SessionSendError {
    SessionSendError::Refused(format!(
        "Session {session} created · First message not sent\nThe selected folder or branch changed"
    ))
}

/// Refuse an unapplied selection without losing the newly created session.
pub(crate) fn require_checkout(
    session: SessionId,
    disposition: SessionWorkingFolderDisposition,
) -> Result<(), SessionSendError> {
    let reason = match disposition {
        SessionWorkingFolderDisposition::Applied => return Ok(()),
        SessionWorkingFolderDisposition::Pending => "The folder change is still pending",
        SessionWorkingFolderDisposition::Dropped => return Err(checkout_changed(session)),
    };
    Err(SessionSendError::Refused(format!(
        "Session {session} created · First message not sent\n{reason}"
    )))
}

/// Check the original route immediately before an independent handoff.
pub(super) fn require_sender(sender: Option<&ToolSender>) -> Result<(), SessionSendError> {
    require_authorization(sender.map(|sender| &sender.cancel))
}

pub(super) fn require_authorization(
    cancel: Option<&AppendCancellation>,
) -> Result<(), SessionSendError> {
    if cancel.is_some_and(AppendCancellation::is_canceled) {
        return Err(SessionSendError::Denied);
    }
    Ok(())
}

/// Recheck after earlier deliveries and file copies, under the receiver's delivery hold.
pub(super) async fn admit_sender(sender: Option<&ToolSender>) -> Result<(), SessionSendError> {
    if let Some(checkout) = sender.and_then(|sender| sender.checkout.as_ref()) {
        checkout.check().await?;
    }
    require_sender(sender)
}

impl SessionMessageService {
    /// The level currently stored for the hosted sender.
    pub(crate) async fn level(
        &self,
        session: SessionId,
    ) -> Result<PermissionLevel, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok(
                    sidekicks_session::permission_level::read_session_permission_level(
                        reader, &session,
                    )?,
                )
            })
            .await
    }

    /// Resolve the stored copies in order. An unreadable copy refuses the whole send.
    pub(crate) async fn files(
        &self,
        session: SessionId,
        ids: Vec<ArtifactId>,
    ) -> Result<Vec<FilesystemPath>, SessionSendError> {
        self.attachments
            .resolve_attachments(session, ids)
            .await
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?
            .into_iter()
            .map(|file| match file {
                ProviderAttachment::Resolved(file) => file_path(&file.path),
                unresolved @ ProviderAttachment::Unresolved(_) => Err(SessionSendError::Refused(
                    compose_attachment_text(&unresolved),
                )),
            })
            .collect()
    }

    /// Resolve every incoming copy for the selected driver's file tools, including WSL.
    pub(super) async fn stage_received_files(
        &self,
        target: &SessionDirectoryEntry,
        target_id: SessionId,
        attachments: impl ExactSizeIterator<Item = (FilesystemPath, StagingSource)> + Send,
        cancel: Option<&AppendCancellation>,
    ) -> Result<Vec<FilesystemPath>, SessionSendError> {
        let driver = self.directory.providers.lookup(&target.provider)?;
        let picture_refusal = driver.picture_refusal();
        let mut copies = Vec::with_capacity(attachments.len());
        for (file, source) in attachments {
            require_authorization(cancel)?;
            let copied = self
                .staging
                .copy_for_message(target_id, source, picture_refusal.as_ref(), cancel.cloned())
                .await;
            match copied.map_err(|error| match error {
                HandlerError::Canceled => SessionSendError::Denied,
                other => SessionSendError::Staging(other),
            })? {
                Ok(summary) => copies.push(summary.artifact_id),
                Err(cause) => {
                    return Err(SessionSendError::Refused(format!(
                        "Not sent: {} · {}.",
                        file.as_str(),
                        refusal_words(&cause)
                    )));
                }
            }
        }
        let mut attachments = self.files(target_id, copies).await?;
        let place = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                sidekicks_workspace::working_folder::read_working_folder(reader, &target_id)
                    .map(|folder| folder.place)
                    .map_err(|error| SessionSendError::Internal(Box::new(error)))
            })
            .await?;
        if let Some(place) = sidekicks_workspace::wsl::distribution_place(place.as_ref()) {
            let descriptor = self.directory.providers.descriptor(&target.provider)?;
            require_authorization(cancel)?;
            let home =
                sidekicks_provider::wsl::prepare_home(&self.paths.0, place, descriptor, None)
                    .await
                    .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
            for file in &mut attachments {
                let path = home
                    .mounted_path(&self.paths.1, Path::new(file.as_str()))
                    .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
                *file = file_path(&path)?;
            }
        }
        Ok(attachments)
    }

    /// Copy every named file before a provider sees any of them.
    pub(crate) async fn send(
        &self,
        send: SessionMessageSend,
        sender: Option<&ToolSender>,
    ) -> Result<SessionSendAnswer, SessionSendError> {
        let context = send.context;
        let target_id = context.target_session_id;
        let mut attachments = send.files;
        if let Some(path) = first_unreadable(&attachments).await {
            return Ok(SessionSendAnswer::NotSent(format!(
                "Not sent: {path} does not exist or cannot be read."
            )));
        }
        if (!context.is_terminal_target || context.composer_mentions.is_some())
            && !attachments.is_empty()
        {
            let listing = self.directory.read_entries().await?;
            let Some(target) = listing.entries.iter().find(|target| {
                target.has_record
                    && target.id == target_id.text().as_str()
                    && target.origin.is_typed_in_terminal() == context.is_terminal_target
                    && target.recipient().is_some()
                    && target.reference() == context.selected_conversation
            }) else {
                return Ok(SessionSendAnswer::NotSent(
                    "The receiving session changed before the files could be copied.".into(),
                ));
            };
            attachments = match self
                .stage_received_files(
                    target,
                    target_id,
                    attachments.into_iter().map(|file| {
                        let source = StagingSource::File {
                            path: file.as_str().into(),
                            file_name: None,
                        };
                        (file, source)
                    }),
                    sender.map(|sender| &sender.cancel),
                )
                .await
            {
                Err(SessionSendError::Refused(reason)) => {
                    return Ok(SessionSendAnswer::NotSent(reason));
                }
                result => result?,
            };
        }
        require_sender(sender)?;
        let message_id = send.message_id;
        let id = target_id.to_string();
        let name = context.target_name.clone();
        let kind = SessionMessageKind::Message {
            body: send.body,
            sender_level: send.sender_level,
            hop_chain: self.states.hop_chain(
                context.source.peer_id().ok_or(SessionSendError::Denied)?,
                context.run_id,
            ),
        };
        let (created_at, outcome) = self
            .dispatch(context, message_id, kind, attachments, sender)
            .await?;
        let result = match outcome {
            SessionMessageSent::Sent => SessionSendResult::Sent { name, id },
            SessionMessageSent::Queued => SessionSendResult::Queued { name, id },
            SessionMessageSent::Refused { words } => SessionSendResult::Refused {
                name,
                id,
                reason: words,
            },
        };
        Ok(SessionSendAnswer::State { created_at, result })
    }

    /// An answer, wake-up or reminder follows the same pause and delivery rules as a send.
    pub(super) async fn arrive(
        &self,
        target: SessionId,
        terminal: bool,
        sender: MessageSource,
        sender_name: String,
        kind: SessionMessageKind,
        id: QueueItemId,
    ) -> Result<(), SessionSendError> {
        let listing = self.directory.read_entries().await?;
        // A temporarily unverifiable recipient can be checked again. Do not bind a
        // refusal (or a different provider's delivery) to this wake's permanent id.
        let Some(entry) = listing.entries.iter().find(|entry| {
            entry.origin.is_typed_in_terminal() == terminal
                && entry.recipient() == Some(target)
                && (terminal || entry.has_record)
        }) else {
            if !terminal && !self.accepting(target).await? {
                return Ok(());
            }
            return Err(SessionSendError::Refused(format!(
                "The original receiving session {target} could not be verified."
            )));
        };
        let context = SendContext {
            target_session_id: target,
            sender_name,
            target_name: entry.name.clone().unwrap_or_else(|| entry.id.clone()),
            selected_conversation: entry.reference(),
            is_terminal_target: terminal,
            source: sender,
            run_id: None,
            tool_call_id: None,
            waiting: false,
            composer_mentions: None,
            composer_attachments: Vec::new(),
        };
        // An explicit refusal is a completed attempt. Retrying the same receipt
        // cannot make it a success, while a directory or storage error may clear.
        self.dispatch(context, id, kind, Vec::new(), None).await?;
        Ok(())
    }

    /// A held result appears as an incoming message without launching a second turn.
    pub(super) async fn held_reply(
        &self,
        key: &super::waits::WaitKey,
        wake: QueueItemId,
        source: MessageSource,
        name: String,
        body: String,
    ) -> Result<(), SessionSendError> {
        let listing = self.directory.read_entries().await?;
        let Some(target) = listing
            .entries
            .iter()
            .find(|entry| entry.has_record && entry.id == key.0.text().as_str())
        else {
            return Ok(());
        };
        let context = SendContext {
            target_session_id: key.0,
            sender_name: name.clone(),
            target_name: target.name.clone().unwrap_or_else(|| target.id.clone()),
            selected_conversation: target.reference(),
            is_terminal_target: false,
            source,
            run_id: None,
            tool_call_id: Some(key.1.clone()),
            waiting: false,
            composer_mentions: None,
            composer_attachments: Vec::new(),
        };
        self.record_held_reply(
            SessionMessageDelivery {
                target: SessionMessageTarget::Hosted(key.0),
                message_id: wake,
                sender: context.peer_sender().ok_or(SessionSendError::Denied)?,
                sender_name: name,
                attachments: Vec::new(),
                kind: SessionMessageKind::Answer { body },
            },
            &context,
        )
        .await
    }

    /// Check the original route before accepting any saved result. A terminal sender
    /// leaves the receipt on the receiving conversation.
    pub(super) async fn receipt(
        &self,
        message_id: QueueItemId,
        sender: &SessionMessageSender,
        target: &SessionMessageTarget,
        origin: MessageSource,
    ) -> Result<Option<(WireInstant, SessionMessageSent)>, SessionSendError> {
        let Some(source) = sender.session_id() else {
            return Ok(None);
        };
        let sender_log = matches!(origin, MessageSource::Hosted(_)).then_some(source);
        let receiver_log = match target {
            SessionMessageTarget::Hosted(id) if Some(*id) != sender_log => Some(*id),
            _ => None,
        };
        let prior = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                // Deleting the session being waited on leaves only the caller's copy
                // of its wake. A crash after posting can precede removal of the wait.
                let id = message_id.to_string();
                for log in sender_log.into_iter().chain(receiver_log) {
                    if let Some(receipt) = read_message_receipt(reader, log, &id)? {
                        return Ok::<_, SessionSendError>(Some(receipt));
                    }
                }
                Ok(None)
            })
            .await?;
        let Some((created_at, send)) = prior else {
            return Ok(None);
        };
        let same_target = match target {
            SessionMessageTarget::Hosted(id) => {
                (!send.is_terminal_target || send.by_person) && send.target_session_id == *id
            }
            SessionMessageTarget::Terminal(id) => {
                send.is_terminal_target && send.target_session_id.text().as_str() == id
            }
        };
        if !same_target
            || send.message_id != message_id.to_string()
            || send.source_session_id != source.text().as_str()
            || send.sender_origin != origin.origin()
            || send.by_person != matches!(sender, SessionMessageSender::Person(_))
        {
            return Err(SessionSendError::Refused(
                "This message ID already belongs to another delivery.".to_owned(),
            ));
        }
        let result = match send.state {
            SessionMessageState::Queued => SessionMessageSent::Queued,
            SessionMessageState::Refused | SessionMessageState::NotDelivered => {
                SessionMessageSent::Refused {
                    words: send.reason.unwrap_or_else(|| "Not delivered".to_owned()),
                }
            }
            SessionMessageState::Sent
            | SessionMessageState::Delivered
            | SessionMessageState::Held
            | SessionMessageState::Replied => SessionMessageSent::Sent,
        };
        Ok(Some((created_at, result)))
    }

    async fn dispatch(
        &self,
        context: SendContext,
        message_id: QueueItemId,
        kind: SessionMessageKind,
        attachments: Vec<FilesystemPath>,
        sender: Option<&ToolSender>,
    ) -> Result<(WireInstant, SessionMessageSent), SessionSendError> {
        let delivery = SessionMessageDelivery {
            message_id,
            target: if context.is_terminal_target && context.composer_mentions.is_none() {
                SessionMessageTarget::Terminal(context.target_session_id.to_string())
            } else {
                SessionMessageTarget::Hosted(context.target_session_id)
            },
            sender_name: context.sender_name.clone(),
            sender: context.peer_sender().ok_or(SessionSendError::Denied)?,
            kind,
            attachments,
        };
        let target = context.target_session_id;
        let _hold = self
            .deliveries
            .acquire_all([
                context.source.peer_id().ok_or(SessionSendError::Denied)?,
                target,
            ])
            .await;
        if (context.composer_mentions.is_some() || context.tool_call_id.is_none())
            && let Some(previous) = self
                .receipt(
                    message_id,
                    &delivery.sender,
                    &delivery.target,
                    context.source,
                )
                .await?
        {
            return Ok(previous);
        }
        if context.composer_mentions.is_some() {
            self.require_writer(context.source.peer_id().ok_or(SessionSendError::Denied)?)
                .await?;
        }
        if !context.is_terminal_target
            && matches!(delivery.kind, SessionMessageKind::Message { .. })
        {
            self.require_writer(target).await?;
        }
        if !self.states.open(
            &delivery,
            context.clone(),
            sender.and_then(|sender| sender.terminal.as_ref()),
        ) {
            return Err(SessionSendError::Refused(
                "This message is already being delivered.".to_owned(),
            ));
        }
        let sent = self.deliver(delivery, &context, sender).await;
        if matches!(
            sent,
            Ok((_, SessionMessageSent::Sent | SessionMessageSent::Queued))
        ) {
            let _subscribers = self.incoming.send(target);
        } else {
            self.states.close(&message_id.to_string());
        }
        sent
    }
}

pub(super) fn file_path(path: &Path) -> Result<FilesystemPath, SessionSendError> {
    FilesystemPath::new(path.to_string_lossy().into_owned())
        .map_err(|error| SessionSendError::Internal(Box::new(error)))
}

// The first named file the daemon cannot open for reading, by the path as sent; read before any
// file stages, so one unreadable path stages none.
pub(super) async fn first_unreadable(files: &[FilesystemPath]) -> Option<String> {
    for file in files {
        if !tokio::fs::metadata(file.as_str())
            .await
            .is_ok_and(|item| item.is_file())
            || tokio::fs::File::open(file.as_str()).await.is_err()
        {
            return Some(file.as_str().to_owned());
        }
    }
    None
}

// The store's cause for a file it would not stage, in words an agent reads after the path.
fn refusal_words(cause: &SessionAttachmentRefusalCause) -> String {
    match cause {
        SessionAttachmentRefusalCause::CountLimit(refusal) => {
            format!("at most {} files per message", i64::from(refusal.limit))
        }
        SessionAttachmentRefusalCause::Limit(refusal) => match refusal.reason {
            SessionAttachmentLimitReason::Folder => "a folder".to_owned(),
            SessionAttachmentLimitReason::ProviderTakesNoAttachments => {
                "the session takes no files".to_owned()
            }
            SessionAttachmentLimitReason::CardWaiting => "a card waits on the person".to_owned(),
        },
        SessionAttachmentRefusalCause::ProviderRefused(refusal) => {
            refusal.provider_message.as_str().to_owned()
        }
        SessionAttachmentRefusalCause::CopyFailed(failure) => failure.detail.as_str().to_owned(),
        SessionAttachmentRefusalCause::DiskFull(_) => "the disk is full".to_owned(),
        SessionAttachmentRefusalCause::IngestBusy(_) => "busy · try again".to_owned(),
    }
}
