//! A protected entry is a party before it is an agent command. Only the provider
//! that owns this launch may choose an execution path. A fork can ask before
//! adoption without moving ordinary command or askpass ownership.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::inspector::SessionProviderEventHook;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_platforms::sandbox_programs::{install_command_prefix, prefix_process_alive};
use sidekicks_platforms::{HeldFolder, PinnedProcess};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use uuid::Uuid;

use super::endpoint::CommandEndpoint;
use super::guest::Operation;
use super::{
    AdmittedParty, COMMAND_CHANNEL_KEY_VARIABLE, COMMAND_CHANNEL_VARIABLE, ChannelPublicKey,
    CommandChannel, DaemonRequest, PartyId, REQUESTS_FOLDER, is_same_running_process,
    public_key_hex,
};
use crate::driver::command_sandbox::StepCommands;
use crate::driver::command_sandbox::stdio::{PrefixCommand, StdioSandbox};
use crate::process_identity::ProviderProcessIdentity;

mod report;

pub use report::{Negotiation, ProgramKey};

/// The marker follows the party key through the restart. No provider is chosen by environment.
pub(crate) const PROTECTED_PREFIX: &str = "--protected-prefix=";

/// The guest owner opens a captured relay or prepares a provider's own prefix.
#[derive(Serialize, Deserialize)]
pub enum GuestLaunch {
    /// An already pinned executor.
    Executor(Uuid),
    /// A new process whose pin will arrive after launch.
    Prefix(ProviderId),
}

impl GuestLaunch {
    pub(super) fn executor(&self) -> Option<Uuid> {
        match self {
            Self::Executor(key) => Some(*key),
            Self::Prefix(_) => None,
        }
    }
}

/// Only bounded fields, after a non-consuming read. Never treat them as provenance.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookInput {
    /// Peer pin in the originating process namespace.
    pub(crate) creator: u32,
    /// The session reported by the hook.
    pub session: String,
    /// The reported event.
    pub event: String,
    /// A fingerprint to compare with a catalog, without disclosing the command.
    pub line: [u8; 32],
}

impl fmt::Debug for HookInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HookInput")
    }
}

/// Facts matched to the actual process by the machine that launched it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct Provenance {
    pub(super) launch: Uuid,
    pub(super) isolation: Isolation,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) enum Isolation {
    Namespace,
    ProviderSocket,
    Unproven,
}

/// What the trusted owner could establish for this launch.
pub enum Origin {
    /// The original provider's command inside its distinct sandbox namespaces.
    Isolated,
    /// A bounded input on a provider-created socket under a verified direct launch.
    ProviderInput(HookInput),
    /// No native exemption can be considered.
    Other,
}

/// The provider chooses within the owner's evidence for this one admission.
pub trait PrefixPolicy: Send + Sync {
    /// The exact spawn that authenticated this channel's command notes.
    fn process(&self) -> ProviderProcessIdentity;
    /// Resolve without waiting on initialization that might itself depend on the prefix.
    fn decide(&self, origin: Origin) -> Decision;
    /// The settings confirmed for this process only.
    fn programs(&self) -> &Programs;
    /// Supplement launch evidence only with this process's own provider catalog.
    fn note_hooks(&self, hooks: &[SessionProviderEventHook]);
}

/// The provider's choice. Only the owning kernel can issue a wrapped plan.
pub enum Decision {
    /// An identified native command inside the original provider sandbox.
    Native,
    /// An identified provider hook.
    Hook,
    /// A verified startup event that must finish before initialization.
    StartupHook,
    /// A protected local tool server.
    Protect {
        /// Driver whose guest counterpart owns this policy in a distribution.
        provider: ProviderId,
        /// The native runtime shared by the driver's other tools.
        driver: Arc<dyn StepCommands>,
    },
    /// No launch.
    Refuse,
}

/// The launch can receive hooks before initialization. Only a server waits for
/// the acknowledged settings, and it must still have those settings at dispatch.
pub struct Programs {
    settings: watch::Sender<Settings>,
    launches: report::Launches,
}

enum Settings {
    Starting,
    Pending,
    Ready {
        // The provider may enforce settings we cannot reproduce for a server.
        sandbox: Option<Arc<StdioSandbox>>,
        revision: u64,
    },
    Checking(Option<Arc<StdioSandbox>>, u64),
    Unavailable,
    Retired,
}

impl Settings {
    fn revision(&self) -> u64 {
        match self {
            Self::Starting => 0,
            Self::Ready { revision, .. } | Self::Checking(_, revision) => *revision,
            Self::Pending | Self::Unavailable | Self::Retired => 1,
        }
    }
}

impl Default for Programs {
    fn default() -> Self {
        Self {
            settings: watch::Sender::new(Settings::Starting),
            launches: report::Launches::default(),
        }
    }
}

impl Programs {
    /// A startup hook can block the initialization reply. No other event
    /// can use this interval to dispense with a catalog match.
    pub fn starting(&self) -> bool {
        matches!(&*self.settings.borrow(), Settings::Starting)
    }

    /// Close the startup exception the instant the provider answers initialize.
    pub async fn end_startup(
        &self,
        endpoint: &CommandEndpoint,
        key: Option<Uuid>,
    ) -> io::Result<()> {
        self.settings.send_if_modified(|state| {
            if !matches!(state, Settings::Starting) {
                return false;
            }
            *state = Settings::Pending;
            true
        });
        if let Some(guest) = endpoint.guest() {
            let launch = key.ok_or(io::ErrorKind::NotConnected)?;
            if guest.advance(launch, 1).await.is_err() {
                self.settings.send_replace(Settings::Retired);
                guest.retire(launch).await?;
            }
        }
        Ok(())
    }

    fn authorize(&self, action: Action) -> io::Result<watch::Ref<'_, Settings>> {
        let settings = self.settings.borrow();
        let allowed = match action {
            Action::Server => matches!(
                *settings,
                Settings::Ready {
                    sandbox: Some(_),
                    ..
                }
            ),
            Action::Native | Action::Hook => matches!(*settings, Settings::Ready { .. }),
            Action::StartupHook => matches!(*settings, Settings::Starting),
            Action::Refuse => true,
        };
        if !allowed {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(settings)
    }

    /// Only a confirmed provider sandbox permits native commands. A server
    /// additionally needs a policy the local runtime can enforce.
    pub fn initialized(&self, native_ready: bool, sandbox: Option<StdioSandbox>) {
        self.settings.send_if_modified(|state| {
            if !matches!(state, Settings::Pending) {
                return false;
            }
            *state = if native_ready {
                Settings::Ready {
                    sandbox: sandbox.map(Arc::new),
                    revision: 1,
                }
            } else {
                Settings::Unavailable
            };
            true
        });
    }
}

/// Only the latest settings revision can supply launch evidence for a hook.
pub struct HookRead {
    policy: Arc<dyn PrefixPolicy>,
    revision: u64,
}

impl HookRead {
    /// A late inspector reply cannot certify a new launch or a changed catalog.
    pub fn keep(self, hooks: &[SessionProviderEventHook]) {
        if let Ok(settings) = self.policy.programs().authorize(Action::Hook)
            && settings.revision() == self.revision
        {
            self.policy.note_hooks(hooks);
        }
    }
}

/// A permission change belongs to the process that requested it even during adoption.
pub struct ProgramChange {
    endpoint: CommandEndpoint,
    launch: Uuid,
    policy: Arc<dyn PrefixPolicy>,
    check: u64,
}

impl ProgramChange {
    /// In a distribution, wait for the owning kernel to close the previous
    /// publication interval before acknowledging the settings change.
    pub async fn suspend_guest(&self) -> io::Result<()> {
        if let Some(guest) = self.endpoint.guest() {
            guest.advance(self.launch, self.check).await?;
        }
        Ok(())
    }

    /// Keep running servers only if this is still their latest read and the
    /// effective settings agree. A superseding read owns its own decision.
    pub fn unchanged(&self, current: Option<&StdioSandbox>) -> bool {
        let mut changed = false;
        self.policy.programs().settings.send_if_modified(|state| {
            let Settings::Checking(previous, check) = state else {
                return false;
            };
            if *check != self.check {
                return false;
            }
            if previous.as_deref() != current {
                changed = true;
                return false;
            }
            *state = Settings::Ready {
                sandbox: previous.clone(),
                revision: self.check,
            };
            true
        });
        !changed
    }

    /// Invalidate the exact launch before waiting on its protected parties.
    /// Fails if their retirement cannot be confirmed on the owning machine.
    pub async fn retire(self) -> io::Result<()> {
        self.policy
            .programs()
            .settings
            .send_replace(Settings::Retired);
        if let Some(channel) = self.endpoint.local() {
            return channel.retire_prefix(self.launch).await;
        }
        let guest = self.endpoint.guest().ok_or(io::ErrorKind::NotConnected)?;
        guest.retire(self.launch).await
    }
}

/// A sealed response. Deliberately omit command plans from diagnostics.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    /// The provider already isolated this invocation.
    Native,
    /// The channel verified a startup event before initialize returned.
    StartupHook,
    /// The channel owner established a provider hook.
    Hook,
    /// This trusted outer command starts the isolated helper.
    Protected(PrefixCommand),
    /// No permission to start.
    Refuse,
}

impl fmt::Debug for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Native => "Native",
            Self::Hook => "Hook",
            Self::StartupHook => "StartupHook",
            Self::Protected(_) => "Protected",
            Self::Refuse => "Refuse",
        })
    }
}

#[derive(Clone)]
pub(super) struct Bound {
    pub(super) pin: PinnedProcess,
    pub(super) launch: Option<Uuid>,
    policy: Option<Arc<dyn PrefixPolicy>>,
    guest_revision: Option<u64>,
}

#[derive(Clone, Default)]
pub(super) struct Providers {
    pub(super) active: Option<Bound>,
    pub(super) candidate: Option<Bound>,
}

impl Providers {
    pub(super) fn bind(&mut self, pin: PinnedProcess) {
        let matches =
            |binding: &Bound| is_same_running_process(&binding.pin, &pin).unwrap_or(false);
        if self.candidate.as_ref().is_some_and(matches) {
            self.active = self.candidate.take();
        } else if !self.active.as_ref().is_some_and(matches) {
            self.active = Some(Bound {
                pin,
                launch: None,
                policy: None,
                guest_revision: None,
            });
            self.candidate = None;
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn current(&self) -> Option<&PinnedProcess> {
        self.active.as_ref().map(|owner| &owner.pin)
    }

    fn owner(&self, launch: Uuid) -> Option<&Bound> {
        self.active
            .iter()
            .chain(&self.candidate)
            .find(|owner| owner.launch == Some(launch))
    }
}

#[derive(Clone, Copy)]
enum Action {
    Server,
    Hook,
    StartupHook,
    Native,
    Refuse,
}

/// One protected launch at one acknowledged settings revision. Carried from
/// the original decision through native release or the guest's final write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permit {
    launch: Uuid,
    revision: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Access {
    permit: Permit,
    action: Action,
}

impl Access {
    pub(super) fn for_verdict(permit: Permit, verdict: &Verdict) -> Self {
        let action = match verdict {
            Verdict::Protected(_) => Action::Server,
            Verdict::Native => Action::Native,
            Verdict::StartupHook => Action::StartupHook,
            Verdict::Hook => Action::Hook,
            Verdict::Refuse => Action::Refuse,
        };
        Self { permit, action }
    }

    pub(super) fn starts_server(self) -> bool {
        matches!(self.action, Action::Server)
    }

    fn check<'a>(&self, programs: &'a Programs) -> io::Result<watch::Ref<'a, Settings>> {
        let settings = programs.authorize(self.action)?;
        if !matches!(self.action, Action::Refuse) && settings.revision() != self.permit.revision {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(settings)
    }

    // The guest owns the launch pin and serializes publication with its
    // retirement. The host checks this same launch's settings at handoff.
    pub(super) fn check_guest(self, policy: &GuestPolicy) -> io::Result<()> {
        let current = lock(policy);
        let (_, owner) = current
            .as_ref()
            .filter(|(key, _)| *key == self.permit.launch)
            .ok_or(io::ErrorKind::NotConnected)?;
        drop(self.check(owner.programs())?);
        Ok(())
    }
}

pub(super) struct Publication {
    providers: watch::Sender<Providers>,
    access: Access,
    party: PinnedProcess,
    folder: Arc<HeldFolder>,
}

impl Publication {
    pub(super) fn for_request(
        channel: &CommandChannel,
        admitted: &AdmittedParty,
        request: &DaemonRequest,
        access: Option<Access>,
    ) -> io::Result<Option<Self>> {
        let access = match (access, admitted.prefix) {
            (Some(access), Some(origin)) if origin.launch == access.permit.launch => access,
            (Some(_), _) => return Err(io::ErrorKind::PermissionDenied.into()),
            (None, Some(_)) if matches!(request, DaemonRequest::Go { .. }) => {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            _ => return Ok(None),
        };
        Ok(Some(Self {
            providers: channel.provider.clone(),
            access,
            party: admitted.process.clone(),
            folder: Arc::clone(
                &channel
                    .prefix
                    .as_ref()
                    .ok_or(io::ErrorKind::NotConnected)?
                    .folder,
            ),
        }))
    }

    pub(super) fn server(&self) -> io::Result<Server> {
        Server::for_launch(&self.providers, self.access.permit.launch, &self.party)
    }

    pub(super) fn publish(self, folder: &Path, name: &str, sealed: &[u8]) -> io::Result<()> {
        let launch = self.access.permit.launch;
        let policy = self
            .providers
            .borrow()
            .owner(launch)
            .ok_or(io::ErrorKind::NotConnected)?
            .policy
            .clone();
        super::files::publish_record(&self.folder, folder, name, sealed, || {
            let pins = self.providers.borrow();
            let owner = pins.owner(launch).ok_or(io::ErrorKind::NotConnected)?;
            let settings = match (&policy, &owner.policy) {
                (Some(original), Some(current)) if Arc::ptr_eq(original, current) => {
                    Some(self.access.check(original.programs())?)
                }
                (None, None)
                    if owner.guest_revision == Some(self.access.permit.revision)
                        || matches!(self.access.action, Action::Refuse) =>
                {
                    // A delegated launch must still be the child the guest
                    // registered. A missing local policy alone proves nothing.
                    let child = super::guest::guest_child_process(launch)?;
                    if !is_same_running_process(&child, &owner.pin)? {
                        return Err(io::ErrorKind::NotConnected.into());
                    }
                    None
                }
                _ => return Err(io::ErrorKind::NotConnected.into()),
            };
            if !prefix_process_alive(&self.party)? || !prefix_process_alive(&owner.pin)? {
                return Err(io::ErrorKind::NotConnected.into());
            }
            Ok((pins, settings))
        })
    }
}

// Held by the existing verdict delivery until the record follower retires
// this party. Cancellation of a local or guest delivery also retires its server.
pub(super) struct Server {
    party: PinnedProcess,
    provider: PinnedProcess,
    launch: Uuid,
    providers: watch::Receiver<Providers>,
}

impl Server {
    pub(super) fn for_launch(
        providers: &watch::Sender<Providers>,
        launch: Uuid,
        party: &PinnedProcess,
    ) -> io::Result<Self> {
        let providers = providers.subscribe();
        let provider = providers
            .borrow()
            .owner(launch)
            .ok_or(io::ErrorKind::NotConnected)?
            .pin
            .clone();
        Ok(Self {
            party: party.clone(),
            provider,
            launch,
            providers,
        })
    }

    // The follower owns the party's exit watch. A rebind with the same launch
    // (fork adoption) keeps this claim. A different process must end it.
    pub(super) async fn serve(mut self) -> io::Result<()> {
        let launch = self.launch;
        tokio::select! {
            _ = self.providers.wait_for(|pins| pins.owner(launch).is_none()) => {}
            _ = self.provider.wait_for_end() => {}
            // The guest request can outlive its client's read of the reply.
            result = self.party.wait_for_end() => return result,
        }
        if self.party.hang_up()?
            && tokio::time::timeout(super::stop::COMMAND_STOP_WAIT, self.party.wait_for_end())
                .await
                .is_err()
        {
            self.party.kill()?;
        }
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Err(error) = self.party.hang_up() {
            tracing::warn!(kind = ?error.kind(), "could not retire a protected server");
        }
    }
}

pub(super) type GuestPolicy = Mutex<Option<(Uuid, Arc<dyn PrefixPolicy>)>>;

pub(super) struct Entry {
    folder: Arc<HeldFolder>,
    pub(super) program: PathBuf,
    pub(super) marker: String,
}

pub(super) fn install(
    held: HeldFolder,
    folder: &Path,
    wrapper: &Path,
    provider: &str,
    key: &ChannelPublicKey,
) -> Option<Entry> {
    let marker = format!("{PROTECTED_PREFIX}{provider}");
    let installed = install_command_prefix(
        &held,
        &folder.join(REQUESTS_FOLDER),
        wrapper,
        &marker,
        [
            (COMMAND_CHANNEL_VARIABLE, folder.as_os_str()),
            (COMMAND_CHANNEL_KEY_VARIABLE, public_key_hex(key).as_ref()),
        ],
    );
    match installed {
        Ok(program) => program.map(|program| Entry {
            program,
            marker,
            folder: Arc::new(held),
        }),
        Err(error) => {
            tracing::warn!(kind = ?error.kind(), "the protected command entry is unavailable");
            None
        }
    }
}

impl CommandChannel {
    /// Open the provider's normal channel and install a protected entry where available.
    pub fn open_prefix(
        folder: PathBuf,
        reader: Arc<dyn CallerProcessReader>,
        wrapper: &Path,
        askpass: &Path,
        id: &ProviderId,
    ) -> io::Result<Self> {
        Self::create(folder, reader, wrapper, askpass, Some(id.as_str()))
            .map(|(channel, _)| channel)
    }

    pub(super) async fn retire_prefix(&self, launch: Uuid) -> io::Result<()> {
        self.provider.send_modify(|providers| {
            for owner in providers.active.iter_mut().chain(&mut providers.candidate) {
                if owner.launch == Some(launch) {
                    owner.launch = None;
                    owner.policy = None;
                }
            }
        });
        // Revocation comes first. No later verdict can pass the writer's
        // ownership check, including one still in the blocking writer queue.
        let parties: Vec<_> = lock(&self.parties)
            .by_id
            .values()
            .filter(|party| party.is_server && party.prefix.is_some_and(|p| p.launch == launch))
            .map(|party| party.process.clone())
            .collect();
        let ended = futures::future::try_join_all(parties.iter().map(PinnedProcess::wait_for_end));
        tokio::time::timeout(super::stop::COMMAND_STOP_WAIT, ended).await??;
        Ok(())
    }

    pub(super) fn advance_prefix(&self, launch: Uuid, revision: u64) -> io::Result<()> {
        let mut held = false;
        self.provider.send_modify(|pins| {
            for owner in pins.active.iter_mut().chain(&mut pins.candidate) {
                if owner.launch == Some(launch)
                    && let Some(stored) = &mut owner.guest_revision
                {
                    *stored = (*stored).max(revision);
                    held = true;
                }
            }
        });
        if !held {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(())
    }

    pub(super) fn prepare(
        &self,
        pin: PinnedProcess,
        launch: Uuid,
        policy: Option<Arc<dyn PrefixPolicy>>,
    ) {
        self.provider.send_modify(|providers| {
            providers.candidate = Some(Bound {
                pin,
                launch: Some(launch),
                guest_revision: policy.is_none().then_some(0),
                policy,
            });
        });
    }
}

impl CommandEndpoint {
    /// Real static entry on the owning OS, absent on an unsupported host or failed install.
    pub fn protected_program(&self) -> Option<&Path> {
        self.local()
            .and_then(|channel| channel.prefix.as_ref().map(|entry| entry.program.as_path()))
            .or_else(|| self.guest()?.launch.prefix.as_deref())
    }

    /// Permit a pre-adoption native process to ask for a prefix decision only.
    pub fn prepare_prefix(&self, pin: PinnedProcess, policy: Arc<dyn PrefixPolicy>) {
        if let Some(channel) = self.local() {
            channel.prepare(pin, mint_uuid_v7(), Some(policy));
        }
    }

    /// Resolve the original launch in the guest. Guest forks own distinct channels.
    pub async fn prepare_guest_prefix(
        &self,
        key: Uuid,
        policy: Arc<dyn PrefixPolicy>,
    ) -> io::Result<()> {
        let guest = self.guest().ok_or(io::ErrorKind::NotConnected)?;
        *lock(&guest.policy) = Some((key, policy));
        guest.request(Operation::Prepare(key)).await
    }

    fn original_policy(
        &self,
        pin: Option<PinnedProcess>,
        key: Option<Uuid>,
    ) -> Option<(Uuid, Arc<dyn PrefixPolicy>)> {
        if let Some(channel) = self.local() {
            let pin = pin?;
            let bindings = channel.provider.borrow();
            let owner = bindings
                .active
                .iter()
                .chain(&bindings.candidate)
                .find(|owner| is_same_running_process(&owner.pin, &pin).unwrap_or(false))?;
            Some((owner.launch?, owner.policy.clone()?))
        } else {
            let key = key?;
            Some((key, self.policy(key)?))
        }
    }

    /// Bind the settings revision before asking this process for its catalog.
    pub fn hook_read(&self, pin: Option<PinnedProcess>, key: Option<Uuid>) -> Option<HookRead> {
        let (_, policy) = self.original_policy(pin, key)?;
        let revision = policy.programs().authorize(Action::Hook).ok()?.revision();
        Some(HookRead { policy, revision })
    }

    /// Stop issuing new server grants synchronously, before a settings read can wait.
    pub fn suspend_programs(
        &self,
        pin: Option<PinnedProcess>,
        key: Option<Uuid>,
    ) -> Option<ProgramChange> {
        let (launch, policy) = self.original_policy(pin, key)?;
        let mut check = 0;
        let suspended = policy.programs().settings.send_if_modified(|state| {
            check = state.revision() + 1;
            let (Settings::Ready {
                sandbox: previous, ..
            }
            | Settings::Checking(previous, _)) = state
            else {
                return false;
            };
            policy.note_hooks(&[]);
            *state = Settings::Checking(previous.clone(), check);
            true
        });
        suspended.then(|| ProgramChange {
            endpoint: self.clone(),
            launch,
            policy,
            check,
        })
    }

    fn policy(&self, launch: Uuid) -> Option<Arc<dyn PrefixPolicy>> {
        if let Some(channel) = self.local() {
            return channel.provider.borrow().owner(launch)?.policy.clone();
        }
        let current = lock(&self.guest()?.policy);
        let (key, policy) = current.as_ref()?;
        (*key == launch).then(|| Arc::clone(policy))
    }

    pub(super) fn native_owner(
        &self,
        proof: Provenance,
    ) -> Option<(ProviderProcessIdentity, Permit)> {
        if !matches!(proof.isolation, Isolation::Namespace) {
            return None;
        }
        let owner = self.policy(proof.launch)?;
        let revision = owner.programs().authorize(Action::Native).ok()?.revision();
        Some((
            owner.process(),
            Permit {
                launch: proof.launch,
                revision,
            },
        ))
    }

    pub(super) async fn answer_prefix(
        &self,
        party: PartyId,
        proof: Provenance,
        hook: Option<HookInput>,
        native: Option<Permit>,
        negotiation: Negotiation,
    ) {
        let policy = self.policy(proof.launch);
        let has_note = native.is_some();
        let mut permit = native.unwrap_or_else(|| Permit {
            launch: proof.launch,
            revision: policy
                .as_ref()
                .map_or(0, |owner| owner.programs().settings.borrow().revision()),
        });
        let choice = match &policy {
            None => Decision::Refuse,
            Some(policy) => policy.decide(match (proof.isolation, hook) {
                (Isolation::Namespace, _) if has_note => Origin::Isolated,
                (Isolation::ProviderSocket, Some(input)) => Origin::ProviderInput(input),
                _ => Origin::Other,
            }),
        };
        let mut hold = None;
        let verdict = match (choice, proof.isolation) {
            (Decision::Native, Isolation::Namespace) if has_note => Verdict::Native,
            (Decision::Hook, Isolation::ProviderSocket) => Verdict::Hook,
            (Decision::StartupHook, Isolation::ProviderSocket) => Verdict::StartupHook,
            (Decision::Protect { provider, driver }, _) => {
                let guest = self.guest().map(|guest| (&guest.spawner, &guest.place));
                let attempt = policy.as_ref().and_then(|policy| {
                    let launches = &policy.programs().launches;
                    Some((launches, launches.begin(negotiation)?))
                });
                let wrapped = async {
                    let policy = policy.as_ref().ok_or(io::ErrorKind::NotConnected)?;
                    let mut settings = policy.programs().settings.subscribe();
                    let sandbox = match &*settings
                        .wait_for(|state| {
                            // A startup hook can itself be holding up initialize.
                            // Unknown input must not create a dependency cycle.
                            match state {
                                Settings::Starting => !negotiation.has_greeting,
                                Settings::Pending | Settings::Checking(..) => false,
                                _ => true,
                            }
                        })
                        .await
                        .map_err(|_| io::ErrorKind::NotConnected)?
                    {
                        Settings::Ready {
                            sandbox: Some(current),
                            revision,
                        } => {
                            permit.revision = *revision;
                            current.as_ref().clone()
                        }
                        _ => return Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                    };
                    let plan = sandbox
                        .prepare_prefix(provider, guest, driver.as_ref())
                        .await?;
                    if !matches!(settings.has_changed(), Ok(false)) {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    Ok(plan)
                };
                let result = tokio::time::timeout(Duration::from_secs(35), wrapped)
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
                if let Some((launches, key)) = attempt {
                    launches.complete(key, result.as_ref().err().map(io::Error::kind));
                }
                match result {
                    Ok((command, lease)) => {
                        hold = Some(lease);
                        Verdict::Protected(command)
                    }
                    _ => Verdict::Refuse,
                }
            }
            _ => Verdict::Refuse,
        };
        let request = DaemonRequest::Prefix {
            permit,
            verdict: Box::new(verdict),
        };
        // A protected verdict stays on its originating delivery until the follower
        // retires the party or the original process or channel is lost.
        if let Err(error) = self.send_request(party, &request).await {
            tracing::warn!(kind = ?error.kind(), "could not deliver a protected launch decision");
        }
        drop(hold);
    }
}
