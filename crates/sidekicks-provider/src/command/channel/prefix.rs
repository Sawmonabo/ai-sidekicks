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
use sidekicks_platforms::sandbox_programs::install_command_prefix;
use sidekicks_platforms::{HeldFolder, PinnedProcess};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use uuid::Uuid;

use super::endpoint::CommandEndpoint;
use super::guest::Operation;
use super::{
    COMMAND_CHANNEL_KEY_VARIABLE, COMMAND_CHANNEL_VARIABLE, ChannelPublicKey, CommandChannel,
    DaemonRequest, PartyId, REQUESTS_FOLDER, is_same_running_process, public_key_hex,
};
use crate::driver::command_sandbox::StepCommands;
use crate::driver::command_sandbox::stdio::{PrefixCommand, StdioSandbox};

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
pub struct Programs(watch::Sender<Settings>);

enum Settings {
    Pending,
    Ready(Arc<StdioSandbox>),
    Checking(Arc<StdioSandbox>, Arc<()>),
    Unavailable,
}

impl Default for Programs {
    fn default() -> Self {
        Self(watch::Sender::new(Settings::Pending))
    }
}

impl Programs {
    pub(super) fn ready(&self) -> bool {
        matches!(&*self.0.borrow(), Settings::Ready(_))
    }

    /// Publish once, after the launch settings are acknowledged.
    pub fn initialized(&self, sandbox: Option<StdioSandbox>) {
        self.0.send_if_modified(|state| {
            if !matches!(state, Settings::Pending) {
                return false;
            }
            *state = sandbox.map_or(Settings::Unavailable, |s| Settings::Ready(Arc::new(s)));
            true
        });
    }
}

/// A permission change belongs to the process that requested it even during adoption.
pub struct ProgramChange {
    endpoint: CommandEndpoint,
    launch: Uuid,
    policy: Arc<dyn PrefixPolicy>,
    check: Arc<()>,
}

impl ProgramChange {
    /// Keep running servers only if this is still their latest read and the
    /// effective settings agree. A superseding read owns its own decision.
    pub fn unchanged(&self, current: &StdioSandbox) -> bool {
        let mut changed = false;
        self.policy.programs().0.send_if_modified(|state| {
            let Settings::Checking(previous, check) = state else {
                return false;
            };
            if !Arc::ptr_eq(check, &self.check) {
                return false;
            }
            if previous.as_ref() != current {
                changed = true;
                return false;
            }
            *state = Settings::Ready(Arc::clone(previous));
            true
        });
        !changed
    }

    /// Invalidate the exact launch before waiting on its protected parties.
    /// Fails if their retirement cannot be confirmed on the owning machine.
    pub async fn retire(self) -> io::Result<()> {
        self.policy.programs().0.send_replace(Settings::Unavailable);
        if let Some(channel) = self.endpoint.local() {
            return channel.retire_prefix(self.launch).await;
        }
        let guest = self.endpoint.guest().ok_or(io::ErrorKind::NotConnected)?;
        tokio::time::timeout(
            super::stop::COMMAND_STOP_WAIT * 2,
            guest.request(Operation::Retire(self.launch)),
        )
        .await?
    }
}

/// A sealed response. Deliberately omit command plans from diagnostics.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    /// The provider already isolated this invocation.
    Native,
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

    pub(super) fn holds(&self, launch: Uuid, server: bool) -> bool {
        self.owner(launch).is_some_and(|owner| {
            matches!(owner.pin.record(), Ok(Some(_)))
                && (!server
                    || owner
                        .policy
                        .as_ref()
                        .is_none_or(|policy| policy.programs().ready()))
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
    pub(super) program: PathBuf,
    pub(super) marker: String,
}

pub(super) fn install(
    held: &HeldFolder,
    folder: &Path,
    wrapper: &Path,
    provider: &str,
    key: &ChannelPublicKey,
) -> Option<Entry> {
    let marker = format!("{PROTECTED_PREFIX}{provider}");
    let installed = install_command_prefix(
        held,
        &folder.join(REQUESTS_FOLDER),
        wrapper,
        &marker,
        [
            (COMMAND_CHANNEL_VARIABLE, folder.as_os_str()),
            (COMMAND_CHANNEL_KEY_VARIABLE, public_key_hex(key).as_ref()),
        ],
    );
    match installed {
        Ok(program) => program.map(|program| Entry { program, marker }),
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

    /// An old inspector read must never seed the next process's catalog.
    pub fn note_prefix_hooks(
        &self,
        pin: Option<PinnedProcess>,
        key: Option<Uuid>,
        hooks: &[SessionProviderEventHook],
    ) {
        if let Some((_, policy)) = self.original_policy(pin, key) {
            policy.note_hooks(hooks);
        }
    }

    /// Stop issuing new server grants synchronously, before a settings read can wait.
    pub fn suspend_programs(
        &self,
        pin: Option<PinnedProcess>,
        key: Option<Uuid>,
    ) -> Option<ProgramChange> {
        let (launch, policy) = self.original_policy(pin, key)?;
        let check = Arc::new(());
        let suspended = policy.programs().0.send_if_modified(|state| {
            let (Settings::Ready(previous) | Settings::Checking(previous, _)) = state else {
                return false;
            };
            *state = Settings::Checking(Arc::clone(previous), Arc::clone(&check));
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

    pub(super) async fn answer_prefix(
        &self,
        party: PartyId,
        proof: Provenance,
        hook: Option<HookInput>,
    ) {
        let policy = self.policy(proof.launch);
        let choice = match &policy {
            None => Decision::Refuse,
            Some(policy) => policy.decide(match (proof.isolation, hook) {
                (Isolation::Namespace, _) => Origin::Isolated,
                (Isolation::ProviderSocket, Some(input)) => Origin::ProviderInput(input),
                _ => Origin::Other,
            }),
        };
        let mut hold = None;
        let verdict = match (choice, proof.isolation) {
            (Decision::Native, Isolation::Namespace) => Verdict::Native,
            (Decision::Hook, Isolation::ProviderSocket) => Verdict::Hook,
            (Decision::Protect { provider, driver }, _) => {
                let guest = self.guest().map(|guest| (&guest.spawner, &guest.place));
                let wrapped = async {
                    let policy = policy.as_ref().ok_or(io::ErrorKind::NotConnected)?;
                    let mut settings = policy.programs().0.subscribe();
                    let sandbox = match &*settings
                        .wait_for(|state| {
                            matches!(state, Settings::Ready(_) | Settings::Unavailable)
                        })
                        .await
                        .map_err(|_| io::ErrorKind::NotConnected)?
                    {
                        Settings::Ready(current) => current.as_ref().clone(),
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
                match tokio::time::timeout(Duration::from_secs(35), wrapped).await {
                    Ok(Ok((command, lease))) => {
                        hold = Some(lease);
                        Verdict::Protected(command)
                    }
                    _ => Verdict::Refuse,
                }
            }
            _ => Verdict::Refuse,
        };
        let request = DaemonRequest::Prefix {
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
