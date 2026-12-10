//! Sending one session's message to another: the target resolved by the directory, the named
//! files read all or none and staged as the receiving session's own attachments, and the message
//! handed to the receiving driver, whose `sent` opens the send's entry.
#![expect(
    dead_code,
    reason = "the session_send tool's handler and the composer's `to` send through this"
)]

use std::path::PathBuf;

use sidekicks_agent::tools::session::SessionReference;
use sidekicks_agent::tools::session::send::SessionSendResult;
use sidekicks_artifact::staging::StagingSource;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::draft::{
    SessionAttachmentLimitReason, SessionAttachmentRefusalCause, SessionAttachmentSummary,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSent, SessionMessageTarget,
};

use crate::orchestration::session_directory::{
    CallerReference, SessionDirectoryError, SessionOrigin, resolve_session_reference,
};
use crate::orchestration::session_messages::SessionMessageService;

/// One message a session sends: its caller, the receiving session as the caller named it, the
/// words, the files to stage into the receiver and the caller's permission level.
#[derive(Clone, Debug)]
pub(crate) struct SessionMessageSend {
    /// The sending session.
    pub(crate) sender_session_id: SessionId,
    /// The sending session's name.
    pub(crate) sender_name: String,
    /// The sending session's permission level, which the receiver is told.
    pub(crate) sender_level: PermissionLevel,
    /// The receiving session, by name or id.
    pub(crate) to: SessionReference,
    /// The message's words.
    pub(crate) body: String,
    /// Paths the sender can read, staged into the receiver.
    pub(crate) files: Vec<FilesystemPath>,
    /// The reply chain the message carries on, oldest first.
    pub(crate) hop_chain: Vec<String>,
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
}

/// A send's answer to the calling tool: the state the message reached, or a refusal text the
/// model reads in place of a state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionSendAnswer {
    /// The message's state, with the daemon's id for it.
    State {
        /// The daemon's id for the message.
        message_id: QueueItemId,
        /// Where it stands.
        result: SessionSendResult,
    },
    /// Nothing was sent, for the reason the text gives.
    NotSent(String),
}

impl SessionMessageService {
    /// Sends `send`: resolves its target by the directory, reads every named file before any
    /// stages, stages each into the receiver, and hands the message to the receiver's driver. A
    /// message to the sender itself goes and joins its running turn. Fails as the directory, the
    /// staging store or the driver fails.
    pub(crate) async fn send(
        &self,
        send: SessionMessageSend,
    ) -> Result<SessionSendAnswer, SessionSendError> {
        let listing = self.directory.read_entries().await?;
        let target = match resolve_session_reference(
            &listing.entries,
            &listing.unread,
            &send.sender_session_id,
            &send.to,
            CallerReference::AnySession,
        ) {
            Ok(target) => target.clone(),
            Err(refusal) => return Ok(SessionSendAnswer::NotSent(refusal)),
        };
        if let Some(path) = first_unreadable(&send.files).await {
            return Ok(SessionSendAnswer::NotSent(format!(
                "Not sent: {path} does not exist or cannot be read."
            )));
        }
        let driver = self.directory.providers.lookup(&target.provider)?;
        let (delivery_target, receiver_session_id) = match target.origin {
            SessionOrigin::Hosted => {
                let session_id =
                    SessionId::new(&target.id).expect("a hosted entry's id is its session id");
                (SessionMessageTarget::Hosted(session_id), Some(session_id))
            }
            SessionOrigin::SharedService(_) | SessionOrigin::OnItsOwn(_) => {
                (SessionMessageTarget::Terminal(target.id.clone()), None)
            }
        };
        if let Some(session_id) = receiver_session_id {
            let picture_refusal = driver.picture_refusal();
            if let Err(refusal) = self
                .stage_files(session_id, &send.files, picture_refusal.as_ref())
                .await?
            {
                return Ok(SessionSendAnswer::NotSent(format!("Not sent: {refusal}.")));
            }
        }
        let message_id = QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id");
        // A hosted receiver's turn end reaches no reading, so its send rests at delivered, as an
        // absorbed message's does.
        let rests_at_delivered = receiver_session_id.is_some();
        let delivery = SessionMessageDelivery {
            target: delivery_target,
            message_id,
            sender_session_id: send.sender_session_id,
            sender_name: send.sender_name,
            kind: SessionMessageKind::Message {
                body: send.body,
                sender_level: send.sender_level,
                hop_chain: send.hop_chain,
            },
        };
        let name = target.name.clone().unwrap_or_else(|| target.id.clone());
        let id = target.id.clone();
        // Opened before the driver call, so a reading published during the call finds its entry.
        let entry_id = message_id.to_string();
        self.states
            .open(entry_id.clone(), send.sender_session_id, rests_at_delivered);
        let sent = driver
            .deliver_session_message(delivery)
            .await
            .inspect_err(|_| self.states.close(&entry_id))?;
        let result = match sent {
            SessionMessageSent::Sent => SessionSendResult::Sent { name, id },
            SessionMessageSent::Refused { words } => {
                self.states.close(&entry_id);
                SessionSendResult::Refused {
                    name,
                    id,
                    reason: words,
                }
            }
        };
        Ok(SessionSendAnswer::State { message_id, result })
    }

    // Stages each file into `session_id` as a person's picked file stages, in order; a file the
    // store refuses unstages every one staged before it and answers its path with the store's
    // cause.
    async fn stage_files(
        &self,
        session_id: SessionId,
        files: &[FilesystemPath],
        picture_refusal: Option<&sidekicks_provider::driver::attachments::PictureRefusal>,
    ) -> Result<Result<Vec<SessionAttachmentSummary>, String>, SessionSendError> {
        let mut staged: Vec<SessionAttachmentSummary> = Vec::with_capacity(files.len());
        for file in files {
            let client_staging_id = ClientUuid::new(mint_uuid_v7().to_string())
                .expect("a minted UUID is a client UUID");
            let source = StagingSource::File {
                path: PathBuf::from(file.as_str()),
            };
            match self
                .staging
                .stage(session_id, &client_staging_id, source, picture_refusal)
                .await
                .map_err(|error| SessionSendError::Staging(error.into()))?
            {
                Ok(summary) => staged.push(summary),
                Err(cause) => {
                    for summary in &staged {
                        self.staging
                            .unstage(session_id, &summary.artifact_id)
                            .await
                            .map_err(|error| SessionSendError::Staging(error.into()))?;
                    }
                    return Ok(Err(format!(
                        "{} · {}",
                        file.as_str(),
                        refusal_words(&cause)
                    )));
                }
            }
        }
        Ok(Ok(staged))
    }
}

// The first named file the daemon cannot open for reading, by the path as sent; read before any
// file stages, so one unreadable path stages none.
async fn first_unreadable(files: &[FilesystemPath]) -> Option<String> {
    for file in files {
        if tokio::fs::File::open(file.as_str()).await.is_err() {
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
