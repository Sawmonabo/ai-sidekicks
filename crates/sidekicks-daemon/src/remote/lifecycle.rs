//! Only a matching signed-in grant can use the switch. The local file records an owed
//! turn-off before requesting permission, so a lost reply or an interrupted save cannot
//! leave an approval behind without a way to retire it.

use std::error::Error;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_browser::saves::Staging;
use sidekicks_contracts::account::sign_in::AccountSignInState;
use sidekicks_contracts::device::DeviceNotificationSettingsUpdate;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{
    DisplacedRelay, MachineSettings, RemoteControlApprovals, RemoteControlOwner,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::relay::RelayReconnect;
use sidekicks_contracts::trust_statement::MachineIdentityKey;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_platforms::{NetworkReading, NetworkWatch};
use sidekicks_session::attention::service::AttentionService;
use sidekicks_std::retry::waits::retry_wait;
use sidekicks_std::scheduler::{Scheduler, WakeSignal};
use tokio::sync::{Mutex, broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::direct::DirectPeers;
use super::relay;
use super::shared_ports::SharedPorts;
use crate::daemon::machine_settings::file::{MachineSettingsFile, MachineSettingsFileError};
use crate::hosted_account::{DeviceFollower, HostedSignIn, RemoteGrant};
use crate::ipc::handlers::session::transfer::SessionTransfers;
use crate::ipc::local_gateway::GatewayServices;
use crate::orchestration::session_messages::SessionMessageService;

mod clients;
mod selection;

enum SessionChange {
    Stop,
    Displaced,
    Reconnect,
}

/// Change this computer's Remote Control permission from an admitted settings request.
pub(crate) type UpdateRemoteControl = Arc<
    dyn Fn(bool, CancellationToken) -> BoxFuture<'static, Result<MachineSettings, HandlerError>>
        + Send
        + Sync,
>;

/// Clear exactly the registration whose removal the issuer has confirmed.
pub(crate) struct RemoteCleanup {
    file: Arc<MachineSettingsFile>,
    /// Holds the list lock across the sign-out transaction and publishing the empty list.
    pub(crate) shared_ports: Arc<SharedPorts>,
}

/// One service owns the user's changes and one connected lifetime at a time.
pub(crate) struct RemoteControl {
    account: Arc<HostedSignIn>,
    file: Arc<MachineSettingsFile>,
    scheduler: Arc<Scheduler>,
    shared_ports: Arc<SharedPorts>,
    attention: Arc<AttentionService>,
    messages: Arc<SessionMessageService>,
    transfers: OnceLock<Weak<SessionTransfers>>,
    clients: clients::Requests,
    changes: Mutex<()>,
    // Held only by the cancellable connection scope. A turn-off waits for it to drain.
    connected: Mutex<()>,
    // An outstanding off can change without changing the public switch.
    changed: watch::Sender<()>,
}

/// Installation services shared between sign-out cleanup and the enabled lifetime.
pub(crate) struct RemoteStart {
    staging: Staging,
    file: Arc<MachineSettingsFile>,
    scheduler: Arc<Scheduler>,
    shared_ports: Arc<SharedPorts>,
    attention: Arc<AttentionService>,
}

impl RemoteStart {
    /// Capture exactly the services used for this registration and its cleanup.
    pub(crate) fn new(
        file: &Arc<MachineSettingsFile>,
        scheduler: &Arc<Scheduler>,
        shared_ports: Arc<SharedPorts>,
        attention: &Arc<AttentionService>,
        staging: Staging,
    ) -> Self {
        Self {
            staging,
            file: Arc::clone(file),
            scheduler: Arc::clone(scheduler),
            shared_ports,
            attention: Arc::clone(attention),
        }
    }
}

impl RemoteControl {
    /// Share the enabled machine lifetime without retaining the method registry.
    pub(crate) fn bind_transfers(&self, transfers: &Arc<SessionTransfers>) {
        assert!(self.transfers.set(Arc::downgrade(transfers)).is_ok());
    }

    /// Bind the existing account and settings writer without starting remote work.
    /// Fails if either method is already registered.
    pub(crate) fn new(
        registry: &mut MethodRegistryBuilder,
        account: &Arc<HostedSignIn>,
        start: RemoteStart,
        messages: &Arc<SessionMessageService>,
    ) -> Result<Arc<Self>, RegistrationError> {
        let service = Arc::new(Self {
            account: Arc::clone(account),
            file: start.file,
            scheduler: start.scheduler,
            shared_ports: start.shared_ports,
            attention: start.attention,
            messages: Arc::clone(messages),
            transfers: OnceLock::new(),
            clients: clients::Requests::default(),
            changes: Mutex::new(()),
            connected: Mutex::new(()),
            changed: watch::Sender::new(()),
        });
        let remote = Arc::clone(&service);
        registry.register::<DeviceNotificationSettingsUpdate, _>(move |request, context| {
            let remote = Arc::clone(&remote);
            async move {
                remote
                    .account
                    .notification_settings(
                        &remote.attention,
                        context.origin,
                        request,
                        &context.cancellation,
                    )
                    .await
            }
            .boxed()
        })?;
        let remote = Arc::clone(&service);
        registry.register::<RelayReconnect, _>(move |_, context| {
            let remote = Arc::clone(&remote);
            async move {
                if !context.origin.is_local() {
                    return Err(DomainError::new(
                        "Reconnect at this computer",
                        RefusalCode::AuthCallerRefused,
                    )
                    .into());
                }
                let grant = remote
                    .account
                    .remote_grant()
                    .await
                    .ok_or_else(not_signed_in)?;
                let _change = remote.changes.lock().await;
                let key = remote.account.registration_key(&grant).await?;
                remote
                    .account
                    .with_grant(&grant, async {
                        if context.cancellation.is_cancelled() {
                            return Err(HandlerError::Canceled);
                        }
                        let approvals = remote.file.remote_approvals().await?;
                        if approvals.active.as_ref() != Some(&grant.identity) {
                            return Err(remote_off().into());
                        }
                        remote
                            .file
                            .change_remote(|approvals| {
                                approvals.displaced.retain(|entry| {
                                    entry.owner != grant.identity || entry.key != key
                                });
                            })
                            .await?;
                        grant.set_displaced(false);
                        remote.changed.send_replace(());
                        Ok(EmptyPayload {})
                    })
                    .await
            }
            .boxed()
        })?;
        selection::register(registry, &service, start.staging)?;
        crate::agent_tools::session::remote::register(registry, messages, account, &service)?;
        Ok(service)
    }

    /// Serialize explicit changes even across client disconnects. A failed approval
    /// or local save never starts the transport.
    pub(crate) fn updater(self: &Arc<Self>) -> UpdateRemoteControl {
        let remote = Arc::clone(self);
        Arc::new(move |enabled, cancellation| {
            let remote = Arc::clone(&remote);
            async move {
                // An off requested while an approval is waiting must win even if that
                // approval returns after the local write. Its receipt is already on disk.
                let changes = remote.changed.subscribe();
                let grant = if enabled {
                    remote.account.remote_grant().await
                } else {
                    remote.changed.send_replace(());
                    None
                };
                let _change = remote.changes.lock().await;
                let result = if enabled {
                    let grant = grant.ok_or_else(not_signed_in)?;
                    remote.enable(&grant, &cancellation, changes).await
                } else {
                    remote
                        .file
                        .change_remote(RemoteControlApprovals::disable)
                        .await
                        .map_err(Into::into)
                };
                if result.is_err() {
                    remote.changed.send_replace(());
                }
                if !enabled && result.is_ok() {
                    drop(remote.connected.lock().await);
                    remote.end_deliveries().await;
                }
                result
            }
            .boxed()
        })
    }

    /// Observe sign-in and local intent. A signed-out or unapproved computer has
    /// no network watcher, registration, device feed or connection.
    pub(crate) fn start(
        self: Arc<Self>,
        services: Arc<GatewayServices>,
        mut settings: watch::Receiver<MachineSettings>,
        stop: CancellationToken,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut state = self.account.subscribe();
            let mut changes = self.changed.subscribe();
            // A stop may have cut off retirement after the decision was saved.
            // Missing credentials or an unavailable issuer alone prove neither.
            let signed_out = matches!(
                &state.borrow().account,
                AccountSignInState::SignedOut { .. }
            );
            let disabled = !settings.borrow().remote_control;
            if !stop.is_cancelled() && (signed_out || disabled) {
                self.end_deliveries().await;
            }
            while !stop.is_cancelled() {
                state.mark_unchanged();
                let Some(grant) = stop.run_until_cancelled(self.account.remote_grant()).await
                else {
                    return;
                };
                if let Some(grant) = grant {
                    self.follow(&grant, &mut settings, &mut changes, &services, &stop)
                        .await;
                    if grant.stop.is_cancelled() && !stop.is_cancelled() {
                        self.end_deliveries().await;
                    }
                } else if !matches!(
                    stop.run_until_cancelled(state.changed()).await,
                    Some(Ok(()))
                ) {
                    return;
                }
            }
        })
    }

    async fn enable(
        &self,
        grant: &RemoteGrant,
        cancellation: &CancellationToken,
        mut changes: watch::Receiver<()>,
    ) -> Result<MachineSettings, HandlerError> {
        let owner = &grant.identity;
        if changes.has_changed().unwrap_or(true) {
            return Err(remote_off().into());
        }
        if cancellation.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let approvals = self.file.remote_approvals().await?;
        if approvals.active.as_ref() == Some(owner) {
            if !self
                .account
                .read_permission(grant)
                .await
                .map_err(approval_failure)?
            {
                self.forget(owner).await?;
                return Err(remote_off().into());
            }
            return self
                .account
                .with_grant(grant, async { Ok(self.file.read().await?.settings) })
                .await;
        }
        if approvals.pending_off.contains(owner) {
            self.send_off(grant).await.map_err(approval_failure)?;
        }
        self.account
            .with_grant(grant, async {
                self.file
                    .change_remote(|approvals| {
                        approvals.disable();
                        if !approvals.pending_off.contains(owner) {
                            approvals.pending_off.push(owner.clone());
                        }
                    })
                    .await?;
                Ok(())
            })
            .await?;
        let approved = tokio::select! {
            biased;
            _ = changes.changed() => return Err(remote_off().into()),
            () = cancellation.cancelled() => return Err(HandlerError::Canceled),
            result = self.account.update_permission(grant, true) => {
                result.map_err(approval_failure)?
            }
        };
        if !approved {
            self.forget(owner).await?;
            return Err(remote_off().into());
        }
        self.account
            .with_grant(grant, async {
                if changes.has_changed().unwrap_or(true) {
                    return Err(remote_off().into());
                }
                if cancellation.is_cancelled() {
                    return Err(HandlerError::Canceled);
                }
                Ok(self
                    .file
                    .change_remote(|approvals| {
                        approvals.pending_off.retain(|owed| owed != owner);
                        approvals.active = Some(owner.clone());
                    })
                    .await?)
            })
            .await
    }

    async fn send_off(&self, grant: &RemoteGrant) -> Result<(), HandlerError> {
        if self.account.update_permission(grant, false).await? {
            return Err(DomainError::new(
                "The relay did not confirm Remote Control was turned off",
                RefusalCode::MachineRemoteControlUnavailable,
            )
            .into());
        }
        self.forget(&grant.identity).await
    }

    async fn forget(&self, owner: &RemoteControlOwner) -> Result<(), HandlerError> {
        self.file
            .change_remote(|approvals| {
                clear_owner(approvals, owner);
            })
            .await?;
        Ok(())
    }

    // Changes and session transitions may overlap. Never wait for a new grant
    // while holding the previous grant's resources.
    async fn follow(
        &self,
        grant: &RemoteGrant,
        settings: &mut watch::Receiver<MachineSettings>,
        changes: &mut watch::Receiver<()>,
        services: &Arc<GatewayServices>,
        stop: &CancellationToken,
    ) {
        let Some(mut refused) = self.account.relay_refusal(grant) else {
            return;
        };
        let mut retry = 0;
        while !stop.is_cancelled() && !grant.stop.is_cancelled() {
            let change = self.changes.lock().await;
            changes.mark_unchanged();
            let enabled = settings.borrow_and_update().remote_control;
            let pin_refused = *refused.borrow_and_update();
            let ready = self.reconcile(grant, enabled, pin_refused).await;
            let result = if let Ok(Some(devices)) = ready {
                let connected = self.connected.lock().await;
                drop(change);
                let outcome = self
                    .active(grant, devices, settings, services, stop, &mut refused)
                    .await;
                drop(connected);
                if outcome.as_ref().is_err_and(is_off) {
                    let _change = self.changes.lock().await;
                    // A newer explicit change owns the decision if it won the lock.
                    if changes.has_changed().unwrap_or(true) {
                        continue;
                    }
                    self.end_deliveries().await;
                    self.forget(&grant.identity).await
                } else if outcome.is_ok() {
                    continue;
                } else {
                    outcome
                }
            } else {
                drop(change);
                ready.map(|_| ())
            };
            if let Err(error) = &result {
                failed(error);
            }
            tokio::select! {
                () = stop.cancelled() => return,
                () = grant.stop.cancelled() => return,
                result = refused.changed() => {
                    if result.is_err() {
                        return;
                    }
                    retry = 0;
                }
                _ = changes.changed() => retry = 0,
                _ = settings.wait_for(|current| current.remote_control != enabled) => retry = 0,
                () = sleep(retry_wait(retry)), if result.is_err() => {
                    retry = retry.saturating_add(1);
                }
            }
        }
    }

    async fn reconcile(
        &self,
        grant: &RemoteGrant,
        enabled: bool,
        pin_refused: bool,
    ) -> Result<Option<DeviceFollower>, HandlerError> {
        let approvals = self.file.remote_approvals().await?;
        let same = approvals.active.as_ref() == Some(&grant.identity);
        if enabled && !same {
            // A different account cannot inherit a previous sign-in's approval.
            self.file
                .change_remote(RemoteControlApprovals::disable)
                .await?;
            self.end_deliveries().await;
        }
        // Keep both local decisions while the issuer is unreachable. Only an
        // explicit key replacement can release the connection or send a pending off.
        if pin_refused {
            return Ok(None);
        }
        if approvals.pending_off.contains(&grant.identity) {
            self.send_off(grant).await?;
            return Ok(None);
        }
        if !enabled || !same {
            return Ok(None);
        }
        // A durable displacement must still be visible before an offline registration.
        let held = approvals
            .displaced
            .iter()
            .find(|entry| entry.owner == grant.identity);
        let displaced = match held {
            None => false,
            Some(entry) => entry.key == self.account.registration_key(grant).await?,
        };
        Ok(Some(grant.devices(displaced)))
    }

    async fn active(
        &self,
        grant: &RemoteGrant,
        devices: DeviceFollower,
        settings: &mut watch::Receiver<MachineSettings>,
        services: &Arc<GatewayServices>,
        stop: &CancellationToken,
        refused: &mut watch::Receiver<bool>,
    ) -> Result<(), HandlerError> {
        let Some(_hold) = grant.hold() else {
            return Ok(());
        };
        let end = async move {
            tokio::select! {
                () = stop.cancelled() => {}
                () = grant.stop.cancelled() => {}
                _ = refused.changed() => {}
                _ = settings.wait_for(|current| !current.remote_control) => {}
            }
        };
        tokio::pin!(end);
        let mut retry = 0;
        loop {
            let opened = tokio::select! {
                biased;
                () = &mut end => return Ok(()),
                result = NetworkWatch::start() => result,
            };
            let result = match opened {
                Ok(watch) => {
                    self.session(grant, &devices, &watch, services, end.as_mut())
                        .await
                }
                Err(error) => Err(HandlerError::Internal(Box::new(error))),
            };
            match result {
                Ok(()) => return Ok(()),
                Err(error) if is_off(&error) => return Err(error),
                Err(error) => failed(&error),
            }
            devices.unreachable();
            tokio::select! {
                () = &mut end => return Ok(()),
                () = Self::wait(&mut retry, None, self.scheduler.on_wake()) => {}
            }
        }
    }

    async fn register(&self, grant: &RemoteGrant) -> Result<MachineIdentityKey, HandlerError> {
        if !self.account.read_permission(grant).await? {
            return Err(remote_off().into());
        }
        self.account.register(grant).await
    }

    // A displaced connection parks only the dial. Keep following the account for revocation,
    // rename and a turn-off, and never let a wake clear the hold.
    async fn session(
        &self,
        grant: &RemoteGrant,
        follower: &DeviceFollower,
        watch: &NetworkWatch,
        services: &Arc<GatewayServices>,
        mut end: Pin<&mut (dyn Future<Output = ()> + Send)>,
    ) -> Result<(), HandlerError> {
        // An offline start needs the same immediate retry as a lost relay.
        // Subscribe before checking permission, so a change during the call counts.
        let mut network = watch.receiver();
        let mut retry = 0;
        let key = loop {
            let wake = self.scheduler.on_wake();
            let registered = tokio::select! {
                biased;
                () = &mut end => return Ok(()),
                result = self.register(grant) => result,
            };
            match registered {
                Ok(key) => break key,
                Err(error) if is_off(&error) => return Err(error),
                Err(error) => failed(&error),
            }
            follower.unreachable();
            tokio::select! {
                () = &mut end => return Ok(()),
                () = Self::wait(&mut retry, Some(&mut network), wake) => {}
            }
            if network.has_changed().is_err() {
                return Err(HandlerError::Internal("network notifications ended".into()));
            }
        };
        let (connected, connections) = watch::channel(0);
        // Keep the independent workers out of the session's future layout. They still
        // drop with this scope, and only the dial is replaced on reconnect.
        let mut devices = self
            .account
            .follow_devices(grant, watch.receiver(), connections, follower)
            .boxed();
        let transfers = self.transfers.get().and_then(Weak::upgrade);
        let mut messages = follower
            .follow_messages(grant, &self.messages, transfers.as_deref())
            .boxed();
        let mut delivery = async {
            if let Some(service) = &transfers {
                service.follow(grant).await;
            } else {
                std::future::pending::<()>().await;
            }
        }
        .boxed();
        let mut changes = self.changed.subscribe();
        let mut registered = true;
        let mut displaced = self
            .file
            .remote_approvals()
            .await?
            .displaced
            .into_iter()
            .find(|entry| entry.owner == grant.identity);
        if displaced.as_ref().is_some_and(|entry| entry.key != key) {
            self.file
                .change_remote(|approvals| {
                    approvals
                        .displaced
                        .retain(|entry| entry.owner != grant.identity || entry.key == key);
                })
                .await?;
            displaced = None;
        }
        loop {
            grant.set_displaced(displaced.is_some());
            let direct = Mutex::new(DirectPeers::new(watch.receiver()));
            let result = async {
                let mut dial = self
                    .available(
                        grant,
                        watch.receiver(),
                        &connected,
                        services,
                        registered,
                        &direct,
                    )
                    .boxed();
                registered = false;
                loop {
                    tokio::select! {
                        biased;
                        () = &mut end => return Ok(SessionChange::Stop),
                        () = &mut messages => return Ok(SessionChange::Stop),
                        () = &mut delivery => return Ok(SessionChange::Stop),
                        result = &mut devices => {
                            result?;
                            return Err(HandlerError::Internal("the device feed ended".into()));
                        }
                        result = network.changed() => {
                            result.map_err(|error| HandlerError::Internal(Box::new(error)))?;
                            self.account.network_available();
                        }
                        _ = changes.changed(), if displaced.is_some() => {
                            let approvals = self.file.remote_approvals().await?;
                            if !approvals.displaced.iter()
                                .any(|entry| entry.owner == grant.identity && entry.key == key)
                            {
                                return Ok(SessionChange::Reconnect);
                            }
                        }
                        result = &mut dial, if displaced.is_none() => {
                            result?;
                            return Ok(SessionChange::Displaced);
                        }
                    }
                }
            }
            .await;
            // The dial and its gateways have dropped. Drain leases, resolvers
            // and sockets before releasing the opt-in or sign-out barrier.
            direct.into_inner().shutdown().await;
            match result? {
                SessionChange::Stop => return Ok(()),
                SessionChange::Reconnect => displaced = None,
                SessionChange::Displaced => {
                    let entry = DisplacedRelay {
                        owner: grant.identity.clone(),
                        key: key.clone(),
                    };
                    let mut retry = 0;
                    loop {
                        let save = self
                            .file
                            .change_remote(|approvals| {
                                if approvals.active.as_ref() != Some(&grant.identity)
                                    && !approvals.pending_off.contains(&grant.identity)
                                {
                                    return;
                                }
                                approvals
                                    .displaced
                                    .retain(|held| held.owner != grant.identity);
                                approvals.displaced.push(entry.clone());
                            })
                            .await;
                        match save {
                            Ok(_) => break,
                            Err(error) => failed(&error),
                        }
                        tokio::select! {
                            () = &mut end => return Ok(()),
                            () = Self::wait(&mut retry, None, self.scheduler.on_wake()) => {}
                        }
                    }
                    displaced = Some(entry);
                }
            }
        }
    }

    // A takeover of this copy's key ends both the listener and the connections
    // it opened as a desktop. The account feed outlives this scope.
    async fn available(
        &self,
        grant: &RemoteGrant,
        network: watch::Receiver<NetworkReading>,
        connected: &watch::Sender<u64>,
        services: &Arc<GatewayServices>,
        registered: bool,
        direct: &Mutex<DirectPeers>,
    ) -> Result<(), HandlerError> {
        let scope = grant.stop.child_token();
        let _cancel = scope.clone().drop_guard();
        let (web_zone, zone) = watch::channel(None);
        let (publisher, certificate) = watch::channel(None);
        let _tunnels = self.shared_ports.allow_tunnels(grant, &scope, certificate);
        let certificates =
            self.account
                .serve_certificates(grant, self.shared_ports.listed(), zone, publisher);
        let pushes = self.attention.follow_push(&grant.identity, move |push| {
            self.account.send_push(grant, push)
        });
        let connections = relay::Connections {
            grant,
            direct,
            identity: self.account.identity(),
            stop: scope.clone(),
        };
        let (send, incoming) = mpsc::channel(1);
        let listener = relay::Target::Listener {
            ports: &self.shared_ports,
            web_zone: &web_zone,
            legs: &send,
            connected,
        };
        tokio::select! {
            result = self.connect(grant, network.clone(), listener, &scope, registered) => result,
            () = connections.listen(services, incoming) => Err(HandlerError::Canceled),
            () = self.serve_clients(&connections, network) => Ok(()),
            () = pushes => Err(HandlerError::Canceled),
            () = certificates => Err(HandlerError::Canceled),
        }
    }

    // Recheck registration before listener reconnects. Device negotiation
    // verifies both registrations and never changes the caller's own switch.
    async fn connect(
        &self,
        grant: &RemoteGrant,
        mut network: watch::Receiver<NetworkReading>,
        target: relay::Target<'_>,
        stop: &CancellationToken,
        mut registered: bool,
    ) -> Result<(), HandlerError> {
        let mut retry = 0;
        loop {
            let prior = target.generation();
            let wake = self.scheduler.on_wake();
            let result = async {
                if !registered && matches!(target, relay::Target::Listener { .. }) {
                    self.register(grant).await?;
                }
                registered = false;
                let leg = stop.child_token();
                let _cancel = leg.clone().drop_guard();
                relay::connect(&self.account, grant, network.clone(), target, leg).await
            }
            .await;
            match result {
                Ok(relay::Disconnect::Displaced) => return Ok(()),
                Ok(relay::Disconnect::Redial) => {
                    retry = 0;
                    network.mark_unchanged();
                    continue;
                }
                Ok(relay::Disconnect::Retry) => {}
                Err(error) if is_off(&error) => return Err(error),
                Err(error)
                    if matches!(target, relay::Target::Machine(_))
                        && matches!(&error, HandlerError::Refused(reason)
                            if matches!(reason.code, RefusalCode::MachinePermissionDenied
                                | RefusalCode::ChannelNoCommonProfile)) =>
                {
                    return Err(error);
                }
                Err(error) => failed(&error),
            }
            if prior != target.generation() {
                retry = 0;
                network.mark_unchanged();
            }
            let wait = Self::wait(&mut retry, Some(&mut network), wake);
            if let relay::Target::Machine(destination) = target {
                tokio::select! {
                    () = destination.retry.notified() => retry=0,
                    () = wait => {}
                }
            } else {
                wait.await;
            }
        }
    }

    async fn wait(
        retry: &mut usize,
        network: Option<&mut watch::Receiver<NetworkReading>>,
        mut wake: broadcast::Receiver<WakeSignal>,
    ) {
        let changed = async {
            if let Some(network) = network {
                network.changed().await.ok()
            } else {
                None
            }
        };
        tokio::select! {
            () = sleep(retry_wait(*retry)) => *retry = retry.saturating_add(1),
            Some(()) = changed => *retry = 0,
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) = wake.recv() => *retry = 0,
        }
    }
}

impl RemoteStart {
    /// Use the same settings file and port list as an active connection.
    pub(crate) fn cleanup(&self) -> RemoteCleanup {
        RemoteCleanup {
            file: Arc::clone(&self.file),
            shared_ports: Arc::clone(&self.shared_ports),
        }
    }
}

impl RemoteCleanup {
    /// Forget only this registration under the account lock. Propagate settings write failures.
    pub(crate) async fn clear_approval(
        &self,
        owner: &RemoteControlOwner,
    ) -> Result<(), MachineSettingsFileError> {
        self.file
            .change_remote(|approvals| {
                clear_owner(approvals, owner);
                approvals.displaced.retain(|entry| &entry.owner != owner);
            })
            .await?;
        Ok(())
    }
}

fn clear_owner(approvals: &mut RemoteControlApprovals, owner: &RemoteControlOwner) {
    if approvals.active.as_ref() == Some(owner) {
        approvals.active = None;
    }
    approvals.pending_off.retain(|owed| owed != owner);
}

fn not_signed_in() -> HandlerError {
    DomainError::new("Sign in on this computer", RefusalCode::AccountNotSignedIn).into()
}

/// An unverified or no longer authorized machine may not use this connection.
pub(crate) fn machine_denied() -> HandlerError {
    DomainError::new(
        "No access to this computer",
        RefusalCode::MachinePermissionDenied,
    )
    .into()
}

fn is_off(error: &HandlerError) -> bool {
    matches!(
        error,
        HandlerError::Refused(reason) if reason.code == RefusalCode::MachineRemoteControlOff
    )
}

pub(super) fn remote_off() -> DomainError {
    DomainError::new(
        "Remote Control is off",
        RefusalCode::MachineRemoteControlOff,
    )
}

fn approval_failure(error: HandlerError) -> HandlerError {
    match error {
        HandlerError::Internal(source) => DomainError::new(
            "Couldn't turn on Remote Control · Permission not confirmed",
            RefusalCode::MachineRemoteControlUnavailable,
        )
        .with_source(source)
        .into(),
        HandlerError::Canceled => not_signed_in(),
        HandlerError::Refused(error) => error.into(),
    }
}

fn failed(error: &(dyn Error + 'static)) {
    tracing::warn!(error, "Remote Control could not reach its saved state");
}
