//! One durable operation between two trusted machines. A destination cannot admit work
//! from a verified file receipt. It publishes the session only after the source cutover.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use sidekicks_artifact::payload_store::PayloadStore;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionTargetRequest;
use sidekicks_contracts::session::transfer::{
    SessionTransferActivate, SessionTransferCancel, SessionTransferDestination,
    SessionTransferDiscard, SessionTransferId, SessionTransferPrepare, SessionTransferPreview,
    SessionTransferReceipt, SessionTransferRetry, SessionTransferStart, SessionTransferStatusRead,
    SessionTransferSubscribe, SessionTransferVerify,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::latest_value::watch_changes;
use sidekicks_provider::account::registry::ProviderAccountRegistry;
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_session::create::fork::SessionForks;
use sidekicks_session::create::transfer::TransferError;
use sidekicks_session::directory::list_feed::SessionListFeed;
use sidekicks_session::idle_sleep::SessionIdleSleep;
use sidekicks_shell::table::ShellTable;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::keyed_lock::read_write::KeyedReadWriteLock;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::followers::SessionEventFollowers;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::hosted_account::{HostedSignIn, RemoteGrant};
use crate::orchestration::session_messages::peers::Endpoint;
use crate::remote::lifecycle::RemoteControl;

mod blocks;
mod incoming;
mod outgoing;
mod preview;
mod storage;
mod store;

/// Operation lookups, active work, ownership and source and destination selection.
pub(crate) const SESSION_TRANSFER_STATEMENT_CAPACITY: usize = 7;

/// Shared session services, using the same transition gate as every other writer.
pub(crate) struct TransferStart {
    /// Native and local history publication.
    pub(crate) forks: Arc<SessionForks>,
    /// Session and operation snapshots.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// One transaction queue for receipts and admission.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// Managed attachments.
    pub(crate) payloads: Arc<PayloadStore>,
    /// Current machine client.
    pub(crate) control: Arc<RemoteControl>,
    /// Current account and revocation scope.
    pub(crate) hosted: Arc<HostedSignIn>,
    /// Private storage root held by this service.
    pub(crate) data_folder: RemovalRoot,
    /// Service shutdown.
    pub(crate) stop: CancellationToken,
    /// The queue and session transition.
    pub(crate) transition_lock: Arc<KeyedLock<SessionId>>,
    /// Wake a deferred operation when work changes.
    pub(crate) followers: Arc<SessionEventFollowers>,
    /// Publish changes to local write access, even without a session event.
    pub(crate) list_feed: Arc<SessionListFeed>,
    /// Live conversation ownership.
    pub(crate) provider_sessions: Arc<ProviderSessions>,
    /// Only the local account registry can offer a destination account.
    pub(crate) accounts: Arc<ProviderAccountRegistry>,
    /// Keep a terminal with its original owner.
    pub(crate) shells: Arc<ShellTable>,
    /// Release a safely idle provider without interrupting active work.
    pub(crate) idle_sleep: Arc<SessionIdleSleep>,
    /// Reconsider eligible watches after a change of ownership.
    pub(crate) watch_wake: Arc<Notify>,
}

/// Registered once. Only the enabled Remote Control lifetime drives outbound work.
pub(crate) struct SessionTransfers {
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    forks: Arc<SessionForks>,
    payloads: Arc<PayloadStore>,
    control: Arc<RemoteControl>,
    hosted: Arc<HostedSignIn>,
    data_folder: RemovalRoot,
    stop: CancellationToken,
    transition_lock: Arc<KeyedLock<SessionId>>,
    followers: Arc<SessionEventFollowers>,
    list_feed: Arc<SessionListFeed>,
    provider_sessions: Arc<ProviderSessions>,
    accounts: Arc<ProviderAccountRegistry>,
    shells: Arc<ShellTable>,
    idle_sleep: Arc<SessionIdleSleep>,
    watch_wake: Arc<Notify>,
    previews: Mutex<BTreeMap<SessionTransferId, preview::Offer>>,
    // Block writes share a hold. Verify, activate and discard drain those writes first.
    staging: KeyedReadWriteLock<SessionTransferId>,
    acceptance: Arc<KeyedLock<SessionTransferId>>,
    operations: Arc<KeyedLock<SessionTransferId>>,
    readers: Arc<Mutex<BTreeMap<SessionId, watch::Sender<()>>>>,
    wake: Arc<Notify>,
    running: Mutex<BTreeMap<SessionTransferId, CancellationToken>>,
}

/// Register both public controls and the restricted peer methods. Fail on a duplicate.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    start: TransferStart,
) -> Result<(), RegistrationError> {
    let transfers = Arc::new(SessionTransfers {
        reads: start.reads,
        writer: start.writer,
        forks: start.forks,
        payloads: start.payloads,
        control: start.control,
        hosted: start.hosted,
        data_folder: start.data_folder,
        stop: start.stop,
        transition_lock: start.transition_lock,
        followers: start.followers,
        list_feed: start.list_feed,
        provider_sessions: start.provider_sessions,
        accounts: start.accounts,
        shells: start.shells,
        idle_sleep: start.idle_sleep,
        watch_wake: start.watch_wake,
        previews: Mutex::default(),
        staging: KeyedReadWriteLock::new(),
        acceptance: Arc::new(KeyedLock::new()),
        operations: Arc::new(KeyedLock::new()),
        readers: Arc::default(),
        wake: Arc::default(),
        running: Mutex::default(),
    });
    transfers.control.bind_transfers(&transfers);
    macro_rules! register {
        ($method:ident, $run:ident) => {{
            let service = Arc::clone(&transfers);
            builder.register::<$method, _>(
                move |request: <$method as Method>::Params, context: HandlerContext| {
                    let service = Arc::clone(&service);
                    async move { service.$run(request, context).await }.boxed()
                },
            )?;
        }};
    }
    register!(SessionTransferPreview, preview);
    register!(SessionTransferStart, start);
    register!(SessionTransferStatusRead, read_status);
    register!(SessionTransferCancel, cancel);
    register!(SessionTransferRetry, retry);
    register!(SessionTransferDestination, destination);
    register!(SessionTransferPrepare, prepare);
    register!(SessionTransferReceipt, receipt);
    register!(SessionTransferVerify, verify);
    register!(SessionTransferActivate, activate);
    register!(SessionTransferDiscard, discard);
    blocks::register(builder, Arc::clone(&transfers))?;
    builder.register_subscription::<SessionTransferSubscribe, _>(
        move |request: SessionTargetRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let service = Arc::clone(&transfers);
            async move {
                let id = request.session_id;
                let mut changes = service.subscribe(id);
                changes.mark_changed();
                let feed = watch_changes(changes, move |()| {
                    let service = Arc::clone(&service);
                    async move { service.status(id).await.map(Some) }
                });
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

impl SessionTransfers {
    /// A new signed device reading or listener may release a pending transfer.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    async fn peer(
        &self,
        context: &HandlerContext,
    ) -> Result<(RemoteGrant, Endpoint), HandlerError> {
        let Some((PeerId::Machine { machine_id }, key)) = context.origin.remote_peer() else {
            return Err(denied());
        };
        let grant = self.hosted.remote_grant().await.ok_or_else(denied)?;
        if context.cancellation.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let endpoint = Endpoint::verified(&grant, &machine_id, key).ok_or_else(denied)?;
        Ok((grant, endpoint))
    }
}

fn denied() -> HandlerError {
    DomainError::new(
        "No access to this computer",
        RefusalCode::MachinePermissionDenied,
    )
    .into()
}

fn refuse(message: &'static str) -> HandlerError {
    DomainError::new(message, RefusalCode::SessionChangeRefused).into()
}

fn changed() -> HandlerError {
    refuse("Selection changed · Review the transfer again")
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}

fn transfer_error(error: TransferError) -> HandlerError {
    match error {
        TransferError::Domain(reason) => reason.into(),
        TransferError::Refused(words) => refuse(words),
        cause => {
            let message = match &cause {
                TransferError::Driver(_) => "Check the provider version and conversation history",
                TransferError::Workspace(_) => "Check the workspace and available disk space",
                TransferError::File(_) => "Check file access and available disk space",
                _ => "Couldn’t verify the session · Review the transfer again",
            };
            DomainError::new(message, RefusalCode::SessionChangeRefused)
                .with_source(cause)
                .into()
        }
    }
}

fn remote_error(error: ClientError) -> HandlerError {
    match &error {
        ClientError::Canceled => HandlerError::Canceled,
        ClientError::Remote(reason) if reason.is_refusal(RefusalCode::SessionChangeRefused) => {
            DomainError::new(reason.message.clone(), RefusalCode::SessionChangeRefused)
                .with_source(error)
                .into()
        }
        ClientError::Remote(reason) if reason.is_refusal(RefusalCode::MachinePermissionDenied) => {
            denied()
        }
        _ => internal(error),
    }
}

fn digest(value: &impl serde::Serialize) -> Result<Sha256Hex, HandlerError> {
    let json = serde_json::to_value(value).map_err(internal)?;
    digest_canonical_json(&json).map_err(internal)
}
