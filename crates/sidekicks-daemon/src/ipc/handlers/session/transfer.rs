//! One durable operation between two trusted machines. A destination cannot admit work
//! from a verified file receipt. It publishes the session only after the source cutover.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use sidekicks_artifact::admission::UploadAdmission;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::canonical_json::digest_canonical_json;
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
    SessionTransferStatusRequest, SessionTransferSubscribe, SessionTransferVerify,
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
use sidekicks_shell::table::ShellTable;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::transfer::MoveMarker;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::followers::SessionEventFollowers;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::hosted_account::{HostedSignIn, RemoteGrant};
use crate::ipc::handlers::cloud::CloudMethods;
use crate::orchestration::account_switch::AccountSwitch;
use crate::orchestration::session_messages::SessionMessageService;
use crate::orchestration::session_messages::peers::Endpoint;
use crate::remote::lifecycle::{RemoteControl, machine_denied as denied};

mod blocks;
mod incoming;
mod outgoing;
mod preview;
mod recovery;
mod storage;
mod store;

/// Operation lookups, active work, ownership and source and destination selection.
pub(crate) const SESSION_TRANSFER_STATEMENT_CAPACITY: usize = 7;

/// Shared session services, using the same transition gate as every other writer.
pub(crate) struct TransferStart {
    /// Resume deferred local account moves after a capture releases its source.
    pub(crate) account_switch: Arc<AccountSwitch>,
    /// Resume this computer's pending reports and interrupted patches on release.
    pub(crate) cloud: Weak<CloudMethods>,
    /// Rearm the existing reminder timer when delivery becomes possible again.
    pub(crate) messages: Weak<SessionMessageService>,
    /// Native and local history publication.
    pub(crate) forks: Arc<SessionForks>,
    /// Session and operation snapshots.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// One transaction queue for receipts and admission.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// Current machine client.
    pub(crate) control: Arc<RemoteControl>,
    /// Current account and revocation scope.
    pub(crate) hosted: Arc<HostedSignIn>,
    /// Private storage root held by this service.
    pub(crate) data_folder: RemovalRoot,
    /// Preserve the latest move across offline database replacement.
    pub(crate) move_marker: MoveMarker,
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
    /// Reserve space in the same pool as other attachment uploads.
    pub(crate) admission: Arc<UploadAdmission>,
    /// Reconsider eligible watches after a change of ownership.
    pub(crate) watch_wake: Arc<Notify>,
}

/// Registered once. Only the enabled Remote Control lifetime drives outbound work.
pub(crate) struct SessionTransfers {
    released: ReleaseFollowers,
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    forks: Arc<SessionForks>,
    control: Arc<RemoteControl>,
    hosted: Arc<HostedSignIn>,
    data_folder: RemovalRoot,
    move_marker: MoveMarker,
    stop: CancellationToken,
    transition_lock: Arc<KeyedLock<SessionId>>,
    followers: Arc<SessionEventFollowers>,
    list_feed: Arc<SessionListFeed>,
    provider_sessions: Arc<ProviderSessions>,
    accounts: Arc<ProviderAccountRegistry>,
    shells: Arc<ShellTable>,
    admission: Arc<UploadAdmission>,
    watch_wake: Arc<Notify>,
    previews: Mutex<BTreeMap<SessionTransferId, preview::Offer>>,
    acceptance: Arc<KeyedLock<SessionTransferId>>,
    // Serialize each operation's disk and receipt writes, including late block calls.
    operations: Arc<KeyedLock<SessionTransferId>>,
    readers: Arc<Mutex<BTreeMap<SessionId, Reader>>>,
    wake: watch::Sender<()>,
    running: Mutex<BTreeMap<SessionTransferId, CancellationToken>>,
}

struct Reader {
    changes: watch::Sender<()>,
    depends_on_connection: bool,
}

// The writer publishes without waiting for any follower to query the database.
#[derive(Clone)]
struct ReleaseFollowers {
    account_switch: Arc<AccountSwitch>,
    cloud: Weak<CloudMethods>,
    messages: Weak<SessionMessageService>,
    stop: CancellationToken,
}

impl ReleaseFollowers {
    async fn follow(self, session: SessionId, released: bool) {
        // A completed move away also retires any deferred account choice.
        self.account_switch.follow_after_thaw(session);
        if !released || self.stop.is_cancelled() {
            return;
        }
        tokio::join!(
            async {
                if let Some(messages) = self.messages.upgrade() {
                    messages.arm_reminders().await;
                }
            },
            async {
                if let Some(cloud) = self.cloud.upgrade() {
                    cloud.follow_after_thaw(session, &self.stop).await;
                }
            }
        );
    }
}

/// Register both public controls and the restricted peer methods. Fail on a duplicate.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    start: TransferStart,
) -> Result<(), RegistrationError> {
    let transfers = Arc::new(SessionTransfers {
        released: ReleaseFollowers {
            account_switch: start.account_switch,
            cloud: start.cloud,
            messages: start.messages,
            stop: start.stop.clone(),
        },
        reads: start.reads,
        writer: start.writer,
        forks: start.forks,
        control: start.control,
        hosted: start.hosted,
        data_folder: start.data_folder,
        move_marker: start.move_marker,
        stop: start.stop,
        transition_lock: start.transition_lock,
        followers: start.followers,
        list_feed: start.list_feed,
        provider_sessions: start.provider_sessions,
        accounts: start.accounts,
        shells: start.shells,
        admission: start.admission,
        watch_wake: start.watch_wake,
        previews: Mutex::default(),
        acceptance: Arc::new(KeyedLock::new()),
        operations: Arc::new(KeyedLock::new()),
        readers: Arc::default(),
        wake: watch::Sender::new(()),
        running: Mutex::default(),
    });
    transfers.control.bind_transfers(&transfers);
    transfers.start_cleanup();
    macro_rules! register {
        ($method:ident, $run:ident $(, $action:expr)?) => {{
            let service = Arc::clone(&transfers);
            builder.register::<$method, _>(
                move |request: <$method as Method>::Params, context: HandlerContext| {
                    let service = Arc::clone(&service);
                    async move { service.$run(request, context $(, $action)?).await }.boxed()
                },
            )?;
        }};
    }
    register!(SessionTransferPreview, preview);
    register!(SessionTransferStart, start);
    register!(SessionTransferCancel, cancel);
    register!(SessionTransferRetry, retry);
    register!(SessionTransferDestination, destination);
    // Join the operation queue at dispatch. A discard on the same channel must
    // not overtake a prepare whose handler has yet to be polled.
    let service = Arc::clone(&transfers);
    builder.register_ordered::<SessionTransferPrepare, _, _, _>(
        move |context, request| {
            let service = Arc::clone(&service);
            let context = context.clone();
            let request = request.clone();
            let mut ordered = async move {
                let _operation = service.operations.acquire(request.plan.transfer_id).await;
                tokio::task::yield_now().await;
                service.prepare(request, context).await
            }
            .boxed();
            let started = tokio::task::unconstrained(ordered.as_mut()).now_or_never();
            Ok(started.map_or(ordered, |answer| futures::future::ready(answer).boxed()))
        },
        |ordered| async move { tokio::spawn(ordered).await.map_err(internal)? }.boxed(),
    )?;
    register!(SessionTransferReceipt, receipt);
    register!(SessionTransferVerify, apply, incoming::Action::Verify);
    register!(SessionTransferActivate, apply, incoming::Action::Activate);
    register!(SessionTransferDiscard, apply, incoming::Action::Discard);
    blocks::register(builder, &transfers)?;
    let status = Arc::clone(&transfers);
    builder.register::<SessionTransferStatusRead, _>(
        move |request: SessionTransferStatusRequest, context: HandlerContext| {
            let service = Arc::clone(&status);
            async move {
                service
                    .status(request.session_id, request.transfer_id, context.origin)
                    .await
            }
            .boxed()
        },
    )?;
    builder.register_subscription::<SessionTransferSubscribe, _>(
        move |request: SessionTargetRequest,
              context: HandlerContext,
              subscription_id: SubscriptionId| {
            let service = Arc::clone(&transfers);
            async move {
                let id = request.session_id;
                let mut changes = service.subscribe(id);
                changes.mark_changed();
                let feed = watch_changes(changes, move |()| {
                    let service = Arc::clone(&service);
                    let origin = context.origin.clone();
                    async move { service.status(id, None, origin).await.map(Some) }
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
        self.wake.send_replace(());
        // Only unsettled handovers and retry controls depend on a live grant.
        for reader in sidekicks_std::mutex_lock::lock(&self.readers).values() {
            if reader.depends_on_connection {
                reader.changes.send_replace(());
            }
        }
    }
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
    let message = match error {
        TransferError::Domain(reason) => return reason.into(),
        TransferError::Refused(words) => return refuse(words),
        TransferError::File(error) if error.kind() == std::io::ErrorKind::Interrupted => {
            return HandlerError::Canceled;
        }
        // Preserve the same verified inventory for retryable storage and service failures.
        cause @ (TransferError::File(_)
        | TransferError::Pool(_)
        | TransferError::Database(_)
        | TransferError::Workspace(
            sidekicks_workspace::git::transfer::TransferError::File(_)
            | sidekicks_workspace::git::transfer::TransferError::Interrupted(_)
            | sidekicks_workspace::git::transfer::TransferError::Git(_),
        )) => return internal(cause),
        TransferError::Driver(_) => "Check the provider version and conversation history",
        TransferError::Workspace(_) => "Check the workspace and available disk space",
        TransferError::Record(_)
        | TransferError::Creation(_)
        | TransferError::History(_)
        | TransferError::Binding(_)
        | TransferError::Link(_)
        | TransferError::Append(_) => "Couldn’t verify the session · Review the transfer again",
    };
    DomainError::new(message, RefusalCode::SessionChangeRefused)
        .with_source(error)
        .into()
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
        ClientError::Unavailable { .. }
        | ClientError::Remote(_)
        | ClientError::Reply { .. }
        | ClientError::Request { .. }
        | ClientError::RunFolder(_)
        | ClientError::ScheduledService(_)
        | ClientError::Token { .. } => internal(error),
    }
}

fn digest(value: &impl serde::Serialize) -> Result<Sha256Hex, HandlerError> {
    let json = serde_json::to_value(value).map_err(internal)?;
    digest_canonical_json(&json).map_err(internal)
}
