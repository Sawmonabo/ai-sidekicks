//! Authenticated operations for one enabled installation. A sign-in identifies
//! a grant, but only the Remote Control owner can start its connections.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use sidekicks_contracts::account::sign_in::{AccountSelection, AccountSignOutCause};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::device::history::DeviceLinks;
use sidekicks_contracts::device::{AppVersion, MachineKeyReplacement};
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::machine::registration::{
    MachineRegister, MachineRegisterRequest, MachineRemoteControlRead,
    MachineRemoteControlReadRequest, MachineRemoteControlUpdate, MachineRemoteControlUpdateRequest,
};
use sidekicks_contracts::machine::settings::RemoteControlOwner;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::relay::negotiation::{
    RelayNegotiate, RelayNegotiationRequest, RelayNegotiationResponse,
};
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::trust_statement::{
    MachineIdentityKey, PlatformDescription, TrustStatement, TrustStatementHash,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{CallOrigin, HandlerError};
use sidekicks_store::machine::hosted_account::HostedAccount;
use sidekicks_store::machine::identity_key::{IdentityKeyError, MachineIdentity};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::credential_provider::SignedCalls;
use super::oauth_client::RelayOAuthError;
use super::profile::{call_failure, not_signed_in};
use super::sign_out::SignOut;
use super::{HostedSignIn, HostedSignInStart, Session};
use crate::remote::channel::Peer;

mod actions;
mod call;
mod certificate;
mod feed;
mod link;
mod push;
mod stream;

pub(crate) use self::certificate::PortCertificate;
pub(crate) use self::feed::DeviceFollower;
pub(super) use self::link::{comparison_digits, proposal_proof};

/// One sign-in, including its token renewals. Signing back in starts another
/// grant even if the issuer, user and machine are all unchanged.
#[derive(Clone)]
pub(crate) struct RemoteGrant {
    /// The exact registration to which a local approval belongs.
    pub(crate) identity: RemoteControlOwner,
    /// Ends on local or issuer sign-out and at service shutdown.
    pub(crate) stop: CancellationToken,
    /// Live traffic for this sign-in only, counted by the relay connections.
    pub(crate) relay_devices: Arc<crate::remote::relay::RelayDevices>,
    peers: watch::Sender<Arc<HashMap<PeerId, Peer>>>,
    resources: TaskTracker,
    // Only the session's copy is authoritative. A caller's grant is a selection.
    head: Option<TrustStatementHash>,
    active_devices: Arc<DeviceLinks>,
    key_replacements: Arc<Vec<MachineKeyReplacement>>,
    list: feed::DeviceList,
    links: link::Links,
    revocations: broadcast::Sender<Arc<TrustStatement>>,
}

impl HostedSignInStart {
    /// The installation and issuer are fixed even while a removed user's approval is pending.
    pub(super) fn remote_owner(&self, origin: &SiteOrigin, user: UserId) -> RemoteControlOwner {
        RemoteControlOwner {
            account: AccountSelection {
                expected_user_id: user,
                expected_relay_origin: origin.clone(),
            },
            machine_id: self.machines.machine_id().clone(),
        }
    }
}

impl RemoteGrant {
    pub(super) fn new(services: &HostedSignInStart, record: &HostedAccount) -> Option<Self> {
        let user = record.user.as_ref()?;
        Some(Self {
            identity: services.remote_owner(&record.relay_origin, user.user_id),
            stop: services.stop.child_token(),
            relay_devices: Arc::default(),
            peers: watch::Sender::new(Arc::default()),
            resources: TaskTracker::new(),
            head: None,
            active_devices: Arc::default(),
            key_replacements: Arc::default(),
            list: feed::DeviceList::default(),
            links: link::Links::default(),
            revocations: broadcast::Sender::new(MAX_CALLS_IN_FLIGHT),
        })
    }

    /// Hold across live resources. Recheck cancellation after joining the drain.
    pub(crate) fn hold(&self) -> Option<TaskTrackerToken> {
        let token = self.resources.token();
        (!self.stop.is_cancelled()).then_some(token)
    }

    /// Follow the keys authorized at this grant's committed statement head.
    pub(crate) fn peers(&self) -> watch::Receiver<Arc<HashMap<PeerId, Peer>>> {
        self.peers.subscribe()
    }

    /// Publish only after the verified continuation has committed.
    pub(super) fn publish(
        &mut self,
        head: TrustStatementHash,
        peers: HashMap<PeerId, Peer>,
        active_devices: DeviceLinks,
        key_replacements: Vec<MachineKeyReplacement>,
    ) {
        self.head = Some(head);
        self.active_devices = Arc::new(active_devices);
        self.key_replacements = Arc::new(key_replacements);
        self.peers.send_if_modified(|current| {
            if **current == peers {
                return false;
            }
            *current = Arc::new(peers);
            true
        });
    }

    /// Terminate both access and all connections before sending a revoke.
    pub(super) fn end(self) -> TaskTracker {
        self.stop.cancel();
        self.links.clear();
        self.peers.send_replace(Arc::default());
        self.resources.close();
        self.resources
    }

    /// Two selections are the same only for the same uninterrupted sign-in.
    pub(crate) fn same_scope(&self, other: &Self) -> bool {
        TaskTracker::ptr_eq(&other.resources, &self.resources) && other.identity == self.identity
    }

    /// Refuse a grant replaced since the caller selected it.
    pub(super) fn check(&self, session: &Session) -> Result<(), HandlerError> {
        if self.stop.is_cancelled()
            || !session
                .remote
                .as_ref()
                .is_some_and(|current| self.same_scope(current))
        {
            return Err(not_signed_in());
        }
        Ok(())
    }
}

impl HostedSignIn {
    /// Restrict installation-owned actions to an authenticated local caller.
    /// Refuse a missing or forwarded identity, including another linked machine.
    pub(crate) fn require_local(&self, origin: &CallOrigin) -> Result<(), HandlerError> {
        if !origin
            .local_device()
            .is_some_and(|device| device.as_str() == self.services.machines.machine_id().as_str())
        {
            return Err(DomainError::new(
                "Only available on this computer",
                RefusalCode::AuthCallerRefused,
            )
            .into());
        }
        Ok(())
    }

    // Keep a token rotation even if the caller abandons the operation.
    async fn verified_calls(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        renew: bool,
    ) -> Result<(SignedCalls, SystemTime), HandlerError> {
        let service = Arc::clone(self);
        let grant = grant.clone();
        let cancel = grant.stop.child_token();
        let _end = cancel.clone().drop_guard();
        self.finishing
            .spawn(async move {
                let mut session = cancel
                    .run_until_cancelled(service.session.lock())
                    .await
                    .ok_or(HandlerError::Canceled)?;
                grant.check(&session)?;
                if renew {
                    service.trade(&mut session).await.map_err(call_failure)?;
                }
                let owner = grant.identity.account;
                let (calls, _) = service
                    .verified_account(
                        &mut session,
                        &owner.expected_relay_origin,
                        owner.expected_user_id,
                        &cancel,
                    )
                    .await?;
                let calls = calls.clone();
                let expires = session
                    .credentials
                    .as_ref()
                    .ok_or_else(not_signed_in)?
                    .expires_at;
                Ok((calls, expires))
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
    }

    /// Pin the observed sign-in before consulting this installation's opt-in.
    pub(crate) async fn remote_grant(&self) -> Option<RemoteGrant> {
        let selected = self.state.borrow().remote.clone()?;
        let session = self.session.lock().await;
        selected.check(&session).ok()?;
        let owner = &selected.identity.account;
        session
            .selected_client(&owner.expected_relay_origin, owner.expected_user_id)
            .ok()?;
        Some(selected)
    }

    /// Serialize the final local approval write with any replacement of the grant.
    pub(crate) async fn with_grant<T>(
        &self,
        grant: &RemoteGrant,
        change: impl Future<Output = Result<T, HandlerError>>,
    ) -> Result<T, HandlerError> {
        let session = self.session.lock().await;
        grant.check(&session)?;
        change.await
    }

    /// Check for a remote turn-off before connecting. Never change the setting here.
    pub(crate) async fn read_permission(
        self: &Arc<Self>,
        grant: &RemoteGrant,
    ) -> Result<bool, HandlerError> {
        let reply = self
            .signed_call::<MachineRemoteControlRead>(
                grant,
                MachineRemoteControlReadRequest {
                    machine_id: grant.identity.machine_id.clone(),
                },
            )
            .await?;
        Ok(reply.enabled)
    }

    /// Record an explicit local change or retry a turn-off owed to this same account.
    pub(crate) async fn update_permission(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        enabled: bool,
    ) -> Result<bool, HandlerError> {
        let reply = self
            .signed_call::<MachineRemoteControlUpdate>(
                grant,
                MachineRemoteControlUpdateRequest {
                    machine_id: grant.identity.machine_id.clone(),
                    enabled,
                    expected_head: None,
                },
            )
            .await?;
        Ok(reply.enabled)
    }

    /// Return the installation key owner used to answer an authenticated channel.
    pub(crate) fn identity(&self) -> Arc<MachineIdentity> {
        Arc::clone(&self.services.identity)
    }

    /// The current registration key. End access if the selected grant lost its key.
    pub(crate) async fn registration_key(
        self: &Arc<Self>,
        grant: &RemoteGrant,
    ) -> Result<MachineIdentityKey, HandlerError> {
        {
            let session = self.session.lock().await;
            grant.check(&session)?;
        }
        let keys = match self.services.identity.key().await {
            Ok(keys) => keys,
            Err(IdentityKeyError::Lost | IdentityKeyError::Changed) => {
                let service = Arc::clone(self);
                let grant = grant.clone();
                return self
                    .finishing
                    .spawn(async move {
                        let mut session = service.session.lock().await;
                        grant.check(&session)?;
                        Err(service.key_changed(&mut session).await)
                    })
                    .await
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
            }
            Err(error) => return Err(HandlerError::Internal(Box::new(error))),
        };
        Ok(keys.identity_key)
    }

    /// Refresh the enrolled machine. Registration never changes the name or key.
    pub(crate) async fn register(
        self: &Arc<Self>,
        grant: &RemoteGrant,
    ) -> Result<MachineIdentityKey, HandlerError> {
        let identity_key = self.registration_key(grant).await?;
        self.signed_call::<MachineRegister>(
            grant,
            MachineRegisterRequest {
                machine_id: grant.identity.machine_id.clone(),
                identity_key: identity_key.clone(),
                platform: HostedSignInStart::platform(),
                service_version: self.services.app_version(),
            },
        )
        .await?;
        Ok(identity_key)
    }

    /// Negotiate a fresh listening or device connection on this grant. The signed
    /// procedure checks the caller and target registrations on every attempt.
    pub(crate) async fn negotiate(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        machine_id: &MachineId,
    ) -> Result<RelayNegotiationResponse, HandlerError> {
        self.signed_call::<RelayNegotiate>(
            grant,
            RelayNegotiationRequest::websocket(machine_id.clone()),
        )
        .await
    }

    // Finish an initiated token trade and a confirmed key change even if the
    // connection owner has already been canceled.
    async fn signed_call<M: Method + 'static>(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        request: M::Params,
    ) -> Result<M::Result, HandlerError>
    where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        let service = Arc::clone(self);
        let grant = grant.clone();
        let cancellation = grant.stop.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        self.finishing
            .spawn(async move {
                let mut session = service.session.lock().await;
                grant.check(&session)?;
                let owner = &grant.identity.account;
                let (calls, _) = service
                    .verified_account(
                        &mut session,
                        &owner.expected_relay_origin,
                        owner.expected_user_id,
                        &cancellation,
                    )
                    .await?;
                if cancellation.is_cancelled() {
                    return Err(HandlerError::Canceled);
                }
                match calls.call::<M>(&request).await {
                    Ok(value) => Ok(value),
                    Err(RelayOAuthError::Procedure(RefusalCode::MachineKeyChanged)) => {
                        Err(service.key_changed(&mut session).await)
                    }
                    Err(error) => Err(call_failure(error)),
                }
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
    }

    async fn key_changed(self: &Arc<Self>, session: &mut Session) -> HandlerError {
        let cause = AccountSignOutCause::MachineKeyChanged;
        // Retire the proof key first, as on local sign-out. If the keychain is
        // unavailable still withdraw access and persist the terminal decision.
        let mut result = self
            .clear_sign_in(session, SignOut::Local(Some(cause)))
            .await;
        if session.signed_in() {
            result = self
                .clear_sign_in(session, SignOut::Untrusted(cause, None))
                .await;
        } else {
            let owed = Arc::clone(&self.revocations);
            self.finishing
                .spawn(async move { owed.send_pending().await });
        }
        match result {
            Ok(()) => call_failure(RelayOAuthError::Procedure(RefusalCode::MachineKeyChanged)),
            Err(error) => HandlerError::Internal(error),
        }
    }
}

impl HostedSignInStart {
    /// The same version accompanies enrollment and later registrations.
    pub(super) fn app_version(&self) -> AppVersion {
        AppVersion::new(self.version.as_str().to_owned())
            .expect("a release version fits the registration")
    }

    /// The same platform label accompanies enrollment and later registrations.
    pub(super) fn platform() -> PlatformDescription {
        PlatformDescription::new(sidekicks_platforms::native_platform().as_ref().to_owned())
            .expect("a platform name fits the description")
    }
}
