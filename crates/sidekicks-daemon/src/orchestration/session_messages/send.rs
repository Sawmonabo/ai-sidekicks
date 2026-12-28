//! Sending one session's message to another: the target resolved by the directory, the named
//! files read all or none and staged as the receiving session's own attachments, and the message
//! committed with its receipt before the receiving driver can accept it.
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
use sidekicks_provider::driver::attachments::{
    ProviderAttachment, ResolvedAttachment, compose_attachment_text,
};
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolStanding, TerminalCaller,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender, SessionMessageSent,
    SessionMessageTarget,
};
use sidekicks_session::messaging::SessionMessagingError;
use sidekicks_session::messaging::paused_queue::{
    MessageSource, has_message_key, read_message_receipt,
};
use sidekicks_session::messaging::receipts;
use sidekicks_session::working_folder::SessionWorkingFolders;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::SessionMessageService;
use super::states::SendContext;
use crate::orchestration::session_directory::{SessionDirectoryEntry, SessionDirectoryError};

/// A discarded arrival consumes its key without proving an outcome.
/// Internal notifications need only the key. A replay also requires a result.
pub(super) struct PreviousDelivery {
    pub(super) recorded: Option<(WireInstant, SessionMessageSent)>,
}

/// A notification uses the existing delivery holds when it answers an open send.
pub(super) struct Arrival {
    pub(super) target: SessionId,
    pub(super) terminal: bool,
    pub(super) sender: MessageSource,
    pub(super) sender_name: String,
    pub(super) kind: SessionMessageKind,
    pub(super) id: QueueItemId,
}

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
        require_checkout(disposition)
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
    /// Claim this exact tool request or composer draft with the first receipt.
    pub(crate) claim: WriteStatement,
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
    /// The host could not confirm a request watch before dispatch. The worker owns retry.
    #[error("the watched request could not be refreshed")]
    RequestRefresh(#[source] HandlerError),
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
pub(crate) fn checkout_changed() -> SessionSendError {
    SessionSendError::Refused(
        "First message not sent · The selected folder or branch changed".into(),
    )
}

/// Refuse an unapplied selection without losing the newly created session.
pub(crate) fn require_checkout(
    disposition: SessionWorkingFolderDisposition,
) -> Result<(), SessionSendError> {
    let reason = match disposition {
        SessionWorkingFolderDisposition::Applied => return Ok(()),
        SessionWorkingFolderDisposition::Pending => "The folder change is still pending",
        SessionWorkingFolderDisposition::Dropped => return Err(checkout_changed()),
    };
    Err(SessionSendError::Refused(format!(
        "First message not sent · {reason}"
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
    async fn files(
        &self,
        session: SessionId,
        ids: Vec<ArtifactId>,
    ) -> Result<Vec<ResolvedAttachment>, SessionSendError> {
        self.attachments
            .resolve_attachments(session, ids)
            .await
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?
            .into_iter()
            .map(|file| match file {
                ProviderAttachment::Resolved(file) => Ok(file),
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
                other @ (HandlerError::Refused(_) | HandlerError::Internal(_)) => {
                    SessionSendError::Staging(other)
                }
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
        let mut attachments = self
            .files(target_id, copies)
            .await?
            .into_iter()
            .map(|file| file_path(&file.path))
            .collect::<Result<Vec<_>, _>>()?;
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
        tool: Option<(&ToolSender, String)>,
    ) -> Result<SessionSendAnswer, SessionSendError> {
        let context = send.context;
        // The protocol prints the address itself, separately from the display label.
        let (sender, name) = match tool {
            Some((sender, name)) => (Some(sender), name),
            None => (None, context.target_name.clone()),
        };
        let target_id = context.target_session_id;
        let mut attachments = send.files;
        if let Some(path) = first_unreadable(&attachments).await {
            return Ok(SessionSendAnswer::NotSent(format!(
                "Not sent: {path} does not exist or cannot be read."
            )));
        }
        if !context.composer_attachments.is_empty()
            || (!context.is_terminal_target && !attachments.is_empty())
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
            let sources = if context.composer_mentions.is_some() {
                let source = context.source.peer_id().ok_or(SessionSendError::Denied)?;
                self.files(source, context.composer_attachments.clone())
                    .await?
                    .into_iter()
                    .map(|file| {
                        let path = file_path(&file.path)?;
                        let selected = self
                            .pipeline
                            .select_attachment(file)
                            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
                        Ok::<_, SessionSendError>((path, StagingSource::Selected(selected)))
                    })
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                attachments
                    .into_iter()
                    .map(|file| {
                        let source = StagingSource::File {
                            path: file.as_str().into(),
                            file_name: None,
                        };
                        (file, source)
                    })
                    .collect()
            };
            attachments = match self
                .stage_received_files(
                    target,
                    target_id,
                    sources.into_iter(),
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
        let kind = SessionMessageKind::Message {
            body: send.body,
            sender_level: send.sender_level,
            hop_chain: self.states.hop_chain(
                context.source.peer_id().ok_or(SessionSendError::Denied)?,
                context.run_id,
            ),
        };
        let holds = self
            .deliveries
            .acquire_all(context.source.peer_id().into_iter().chain([target_id]))
            .await;
        let (created_at, outcome, for_resume) = self
            .dispatch(
                &holds,
                context,
                message_id,
                kind,
                attachments,
                Some((sender, &send.claim)),
            )
            .await?;
        let result = match outcome {
            SessionMessageSent::Sent => SessionSendResult::Sent { name, id },
            SessionMessageSent::Queued => SessionSendResult::Queued {
                name,
                id,
                for_resume,
            },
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
        let holds = self
            .deliveries
            .acquire_all(sender.peer_id().into_iter().chain([target]))
            .await;
        self.arrive_held(
            &holds,
            Arrival {
                target,
                terminal,
                sender,
                sender_name,
                kind,
                id,
            },
        )
        .await
    }

    pub(super) async fn arrive_held(
        &self,
        holds: &[KeyHold<'_, SessionId>],
        arrival: Arrival,
    ) -> Result<(), SessionSendError> {
        let Arrival {
            target,
            terminal,
            sender,
            sender_name,
            kind,
            id,
        } = arrival;
        let address = if terminal {
            SessionMessageTarget::Terminal(target.to_string())
        } else {
            SessionMessageTarget::Hosted(target)
        };
        let peer = SessionMessageSender::Session(sender.peer_id().ok_or(SessionSendError::Denied)?);
        if self.receipt(id, &peer, &address, sender).await?.is_some() {
            return Ok(());
        }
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
            return Err(SessionSendError::Refused(
                "The original receiving session could not be verified.".into(),
            ));
        };
        let context = SendContext {
            target_session_id: target,
            sender_name,
            target_name: entry.label().to_owned(),
            selected_conversation: entry.reference(),
            is_terminal_target: terminal,
            terminal_receiver: entry.terminal_receiver(),
            source: sender,
            run_id: None,
            tool_call_id: None,
            waiting: false,
            composer_mentions: None,
            composer_attachments: Vec::new(),
        };
        // An explicit refusal is a completed attempt. Retrying the same receipt
        // cannot make it a success, while a directory or storage error may clear.
        self.dispatch(holds, context, id, kind, Vec::new(), None)
            .await?;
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
            target_name: target.label().to_owned(),
            selected_conversation: target.reference(),
            is_terminal_target: false,
            terminal_receiver: None,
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

    /// Check the original request before looking up names or touching staged files.
    pub(crate) async fn local_submission(
        &self,
        id: QueueItemId,
        source: SessionId,
        digest: &str,
    ) -> Result<Option<receipts::Submission>, SessionSendError> {
        let saved = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let saved = receipts::submission(reader, id)?;
                let key = sidekicks_contracts::wire::id::ClientUuid::new(id.to_string())
                    .expect("a message id is a client UUID");
                if saved.is_none()
                    && (sidekicks_session::queue_store::QueueItemReader::new(reader)
                        .receipt(&source, &key)?
                        .is_some()
                        || sidekicks_session::checkpoints::resends::reserved(
                            reader, source, &key, None,
                        )?)
                {
                    return Err(SessionSendError::Refused(
                        "This message ID already belongs to another delivery.".into(),
                    ));
                }
                Ok(saved)
            })
            .await?;
        if saved
            .as_ref()
            .is_some_and(|saved| saved.source != source || saved.digest != digest)
        {
            return Err(SessionSendError::Refused(
                "This message ID already belongs to another delivery.".into(),
            ));
        }
        Ok(saved)
    }

    /// A repeat can read its own result, never register a second observer or choose another target.
    pub(crate) async fn replay_tool(
        &self,
        id: QueueItemId,
        saved: &receipts::Submission,
        call: &CallbackToolInvocation,
        wait: bool,
    ) -> Result<String, SessionSendError> {
        let terminal = call.terminal.is_some();
        let target = saved
            .target
            .filter(|_| saved.admitted)
            .ok_or(SessionSendError::Denied)?;
        let source = saved.source;
        let bound = sidekicks_store::events::session::read::session_read_bound(
            &*self.directory.read_damaged_from_sequence,
            &source,
            None,
        );
        let (state, answer) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let log = if terminal { target } else { source };
                let origin = MessageSource::peer(source, terminal).origin();
                if let Some((_, send)) = read_message_receipt(reader, log, &id.to_string())?
                    && send.target_session_id == target
                    && send.sender_origin == origin
                    && send.source_session_id == source.text().as_str()
                    && !send.by_person
                {
                    let answer = if !terminal && send.waiting {
                        receipts::wait_result(reader, &send, bound)?
                    } else {
                        None
                    };
                    return Ok((Some(send.state), answer));
                }
                Ok::<_, SessionSendError>((
                    receipts::terminal(reader, &id.to_string(), source, target, origin)?
                        .map(|(_, state)| state),
                    None,
                ))
            })
            .await?;
        if let Some(answer) = answer {
            return Ok(answer);
        }
        let state = state.ok_or_else(|| {
            SessionSendError::Refused("The original delivery could not be confirmed.".into())
        })?;
        if wait && let Some(answer) = self.terminal_wait_result(call, &saved.digest).await {
            return Ok(answer);
        }
        let words = replay_words(state)?;
        Ok(saved.created.clone().unwrap_or_else(|| words.into()))
    }

    /// Check the original route before accepting any saved result. A terminal sender
    /// leaves the receipt on the receiving conversation.
    pub(super) async fn receipt(
        &self,
        message_id: QueueItemId,
        sender: &SessionMessageSender,
        target: &SessionMessageTarget,
        origin: MessageSource,
    ) -> Result<Option<PreviousDelivery>, SessionSendError> {
        let Some(source) = sender.session_id() else {
            return Ok(None);
        };
        let sender_log = matches!(origin, MessageSource::Hosted(_)).then_some(source);
        let receiver_log = match target {
            SessionMessageTarget::Hosted(id)
            | SessionMessageTarget::Caller { session_id: id, .. } => {
                (Some(*id) != sender_log).then_some(*id)
            }
            SessionMessageTarget::Terminal(_) => None,
        };
        let by_person = matches!(sender, SessionMessageSender::Person(_));
        let target = target.clone();
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                // Deleting a target can leave only the caller's copy of its wake.
                // Skipping a damaged original cannot authorize a fresh delivery.
                let id = message_id.to_string();
                for log in sender_log.into_iter().chain(receiver_log) {
                    let Some((created_at, send)) = read_message_receipt(reader, log, &id)? else {
                        if has_message_key(reader, log, &id)? {
                            return Ok(Some(PreviousDelivery { recorded: None }));
                        }
                        continue;
                    };
                    let same_target = match &target {
                        SessionMessageTarget::Hosted(id) => {
                            (!send.is_terminal_target || send.by_person)
                                && send.target_session_id == *id
                        }
                        SessionMessageTarget::Caller {
                            session_id,
                            conversation,
                        } => {
                            !send.is_terminal_target
                                && send.target_session_id == *session_id
                                && send.receiver_conversation == Some(*conversation)
                                && matches!(
                                    send.content,
                                    Some(SessionMessageKind::TaskResult { .. })
                                )
                        }
                        SessionMessageTarget::Terminal(id) => {
                            send.is_terminal_target && send.target_session_id.text().as_str() == id
                        }
                    };
                    if !same_target
                        || send.message_id != id
                        || send.source_session_id != source.text().as_str()
                        || send.sender_origin != origin.origin()
                        || send.by_person != by_person
                    {
                        return Err(SessionSendError::Refused(
                            "This message ID already belongs to another delivery.".to_owned(),
                        ));
                    }
                    let result = outcome(send.state, send.reason);
                    return Ok(Some(PreviousDelivery {
                        recorded: Some((created_at, result)),
                    }));
                }
                let SessionMessageTarget::Terminal(address) = target else {
                    return Ok(None);
                };
                let target = SessionId::new(&address)
                    .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
                Ok(
                    receipts::terminal(reader, &id, source, target, origin.origin())?.map(
                        |(time, state)| PreviousDelivery {
                            recorded: Some((time, outcome(state, None))),
                        },
                    ),
                )
            })
            .await
    }

    async fn dispatch(
        &self,
        _holds: &[KeyHold<'_, SessionId>],
        context: SendContext,
        message_id: QueueItemId,
        kind: SessionMessageKind,
        attachments: Vec<FilesystemPath>,
        submission: Option<(Option<&ToolSender>, &WriteStatement)>,
    ) -> Result<(WireInstant, SessionMessageSent, bool), SessionSendError> {
        let (sender, claim) =
            submission.map_or((None, None), |(sender, claim)| (sender, Some(claim)));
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
        if claim.is_some()
            && self
                .receipt(
                    message_id,
                    &delivery.sender,
                    &delivery.target,
                    context.source,
                )
                .await?
                .is_some()
        {
            // A detached submission may have committed as its caller disconnected.
            // Its original wait is the only one allowed to observe the outcome.
            return Err(SessionSendError::Refused(
                "This message already has a delivery receipt.".into(),
            ));
        }
        if context.is_terminal_target && context.terminal_receiver.is_none() {
            return Err(SessionSendError::Denied);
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
        let sent = self.deliver(delivery, &context, sender, claim).await;
        if matches!(
            sent,
            Ok((_, SessionMessageSent::Sent | SessionMessageSent::Queued, _))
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

fn outcome(state: SessionMessageState, reason: Option<String>) -> SessionMessageSent {
    match state {
        SessionMessageState::Queued => SessionMessageSent::Queued,
        SessionMessageState::Refused | SessionMessageState::NotDelivered => {
            SessionMessageSent::Refused {
                words: reason.unwrap_or_else(|| "Not delivered".to_owned()),
            }
        }
        SessionMessageState::Sent
        | SessionMessageState::Delivered
        | SessionMessageState::Held
        | SessionMessageState::Replied => SessionMessageSent::Sent,
    }
}

pub(super) fn replay_words(state: SessionMessageState) -> Result<&'static str, SessionSendError> {
    use SessionMessageState as State;
    Ok(match state {
        State::Queued => "This message was already queued.",
        State::Sent => "This message was already sent.",
        State::Delivered => "This message was already delivered.",
        State::Held => "This message is waiting for approval.",
        State::Replied => "The other session already answered this message.",
        State::NotDelivered | State::Refused => {
            return Err(SessionSendError::Refused(
                "Delivery was not confirmed. The message was not sent again.".into(),
            ));
        }
    })
}
