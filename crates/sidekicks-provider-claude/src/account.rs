//! The Claude Code driver's account legs: Claude Code's own acts on one account's home, each run
//! on the folders the caller names, and where its memory import reads and lands.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::FutureExt;
use futures::future::BoxFuture;
use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::provider::account::sign_in::ProviderSignInArm;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::account::command::preferred_guest;
use sidekicks_provider::account::credential_home::{CredentialHome, home_account};
use sidekicks_provider::account::read_folder::{ReadFolder, ReadFolderSelection};
use sidekicks_provider::account::registry::{ProviderAccountRegistry, RegisteredAccount};
use sidekicks_provider::driver::agent_run::AgentRuns;
use sidekicks_provider::driver::child_records::ChildIntent;
use sidekicks_provider::driver::contract::account::{
    MemoryImportStore, ProviderAccountLegs, ProviderHomeSetupLegs, ProviderMemoryImportLegs,
    ProviderObserveLegs, ProviderSignInHandle, ProviderSignInLegs, ProviderSignInObservation,
    ProviderSignInStart, ProviderSignOutProgress, ProviderSwitchLegs, ProviderTokenLimitsLegs,
    ProviderTokenStatusLegs, ProviderWindowTurnLegs, SessionMoveReport, SessionToMove,
    SwitchMovesAccepted,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::{
    DriverServices, HelperModeServices, ProviderAccountFolders, helper_mode_services_over,
};
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_provider::spawn_environment::SessionEnvironment;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::{GuestHome, GuestLaunchCheck};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::DESCRIPTOR;
use crate::lifecycle::ClaudeSessionParts;
use crate::rate_limit_windows::ClaudeUsageProbeModels;
use crate::session::establishment::ClaudeSessionEstablishment;
use crate::session::process::ClaudeLaunchToken;
use crate::session::restart::relaunch::compose_claude_relaunch;
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeEnvironmentSources, ClaudeProcessEnvironmentRequest,
    ClaudeProcessHome, claude_config_folder, compose_claude_process_environment,
    compose_claude_scratch_folder,
};
use crate::spawn::launch::ClaudeProcessLauncher;
use crate::spawn::launch::installed_build::{resolve_claude_build, resolve_guest_build};
use crate::spawn::own_setup::ClaudeOwnSetup;

pub(super) mod credentials;
mod discovery;
pub(super) mod helper_mode;
pub(super) mod limits;
mod memory;
mod sign_in;
mod sign_in_move;
mod sign_out;
mod switch;
mod token_resupply;
mod token_status;
mod window_start;

const SIGN_IN_FOLDER: [&str; 2] = ["claude", "sign-in"];

/// What every Claude Code process on an account's home starts from, which the running daemon's
/// account legs and a helper mode's both hold: a helper mode's bundle, which a driver's services
/// also build, with the spawner, the installed build's search, found as a session's is, and what
/// the process's environment is composed over.
struct ClaudeAccountProcessSources(HelperModeServices);

// The sign-in's configuration must be the same when its process exits and the broker reads
// who signed in. Until admission only the credential store belongs to the new account.
struct CompletedLogin {
    home: CredentialHome,
    command: ClaudeAccountCommand,
}

struct ClaudeAccountCommand {
    executable: ResolvedProviderExecutable,
    temporary: Option<ReadFolder>,
}

/// A session's payer at launch, unaffected by later moves of the live binding.
#[derive(Clone)]
pub(crate) struct ClaudeSessionAccount {
    /// The account charged for a turn on this environment.
    pub(crate) id: ProviderAccountId,
    /// The same account's original registration.
    pub(crate) folders: ProviderAccountFolders,
    /// A distinct native configuration home. Guest placements travel on the guest.
    pub(crate) retained: Option<ReadFolderSelection>,
}

impl ClaudeSessionAccount {
    /// Select a payer before applying a conversation's recovery location.
    pub(crate) fn new(id: ProviderAccountId, folders: ProviderAccountFolders) -> Self {
        Self {
            id,
            folders,
            retained: None,
        }
    }

    /// Verify both the payer and the conversation's configuration at dispatch.
    pub(crate) fn launch_token(&self) -> ClaudeLaunchToken {
        let selection = ClaudeProbeFolders {
            retained: self.retained.clone(),
            ..ClaudeProbeFolders::for_account(self.folders.clone())
        };
        ClaudeLaunchToken::for_probe(selection, None)
    }
}

/// The payer's original folders and any temporary or retained configuration.
#[derive(Clone)]
pub(crate) struct ClaudeProbeFolders {
    folders: Option<Box<ProviderAccountFolders>>,
    temporary: Option<ReadFolderSelection>,
    retained: Option<ReadFolderSelection>,
}

impl ClaudeProbeFolders {
    /// A personal read uses an isolated credential store without an account.
    pub(crate) fn without_account(temporary: ReadFolderSelection) -> Self {
        Self {
            folders: None,
            temporary: Some(temporary),
            retained: None,
        }
    }

    /// Keep the payer even if another account owns the process's configuration.
    pub(crate) fn for_account(folders: ProviderAccountFolders) -> Self {
        Self {
            folders: Some(Box::new(folders)),
            temporary: None,
            retained: None,
        }
    }

    /// Launch on a temporary configuration with the selected account's credentials.
    pub(crate) fn with_temporary(
        folders: ProviderAccountFolders,
        temporary: ReadFolderSelection,
    ) -> Self {
        Self {
            temporary: Some(temporary),
            ..Self::for_account(folders)
        }
    }

    /// Hold the same store and configuration through the guest spawner's final check.
    pub(crate) fn guest_check(&self) -> GuestLaunchCheck<'_> {
        GuestLaunchCheck {
            account: self
                .folders
                .as_deref()
                .map(|folders| (&DESCRIPTOR, folders)),
            temporary: self.temporary.as_ref(),
            progress: None,
        }
    }

    /// A queued native launch must still have its caller and every selected folder.
    /// Keep the guard until the spawner answers.
    pub(crate) fn native_check(
        self,
        cancel: CancellationToken,
    ) -> (DropGuard, impl FnOnce() -> io::Result<()>) {
        (cancel.clone().drop_guard(), move || {
            if let Some(folders) = self.folders {
                folders.verify_entry()?;
            }
            if let Some(folder) = self.temporary {
                folder.verify_entry()?;
            }
            if let Some(folder) = self.retained {
                folder.verify_entry()?;
            }
            if cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        })
    }

    /// Hold the temporary store through recording, handoff and reap, even if
    /// the task waiting for the child goes away.
    pub(crate) fn recorded_check(self) -> (DropGuard, impl FnOnce(&ChildIntent) -> io::Result<()>) {
        let temporary = self.temporary.clone();
        let (guard, check) = self.native_check(CancellationToken::new());
        (guard, move |intent| {
            check()?;
            if let Some(folder) = temporary {
                intent.hold_read_folder(folder)?;
            }
            Ok(())
        })
    }
}

/// Reject a changed credential store or configuration home before trusting a read.
pub(crate) async fn verify_account_home(
    spawner: &Spawner,
    guest: Option<&GuestHome>,
    folders: &ProviderAccountFolders,
) -> Result<(), DriverError> {
    folders.verify().await.map_err(crate::lifecycle::internal)?;
    if let Some(guest) = guest {
        let account =
            home_account(&folders.configuration_folder).map_err(crate::lifecycle::internal)?;
        guest
            .check_account_home(spawner, &DESCRIPTOR, &account)
            .await?;
    }
    Ok(())
}

impl ClaudeAccountCommand {
    fn selection(
        &self,
        folders: &ProviderAccountFolders,
    ) -> Result<ClaudeProbeFolders, DriverError> {
        let temporary = self.temporary.as_ref().ok_or_else(|| {
            crate::lifecycle::internal(io::Error::from(io::ErrorKind::InvalidInput))
        })?;
        Ok(ClaudeProbeFolders::with_temporary(
            folders.clone(),
            temporary.selection(),
        ))
    }

    // Recheck the mounted credential home and the configuration selected at launch
    // before trusting either a process or its answer.
    async fn verify(
        &self,
        sources: &ClaudeAccountProcessSources,
        folders: &ProviderAccountFolders,
    ) -> Result<(), DriverError> {
        verify_account_home(
            &sources.0.spawner,
            self.executable.guest.as_deref(),
            folders,
        )
        .await?;
        if let Some(folder) = &self.temporary {
            let (selected, _) = sources
                .command_folders(&self.executable, folders)
                .await
                .map_err(crate::lifecycle::internal)?;
            if selected != folder.path() {
                return Err(crate::lifecycle::internal(io::Error::from(
                    io::ErrorKind::NotFound,
                )));
            }
            folder.verify().await?;
        }
        Ok(())
    }
}

/// What Claude Code's account legs start their processes from: the sources every Claude Code
/// process on an account's home starts from, and the driver's launcher, which every Claude Code
/// process the driver keeps starts through; the person's own setup, handed to each home at the
/// daemon's start; the driver's models each account's limits read names, which its sessions'
/// events read their windows by; and what a switch moves: the driver's sessions and their
/// bindings, and the ports a resupplied token's relaunch reports to.
pub(crate) struct ClaudeAccountLegs {
    sources: ClaudeAccountProcessSources,
    pool: Arc<DatabaseReadPool>,
    finished_sign_ins: Arc<Mutex<HashMap<ProviderAccountId, CompletedLogin>>>,
    launcher: Arc<ClaudeProcessLauncher>,
    /// The hand-over held while a plugin and its options are installed together.
    pub(crate) own_setup: Arc<ClaudeOwnSetup>,
    usage_probe_models: Arc<ClaudeUsageProbeModels>,
    sessions: OnceLock<Weak<ClaudeSessionEstablishment>>,
    agents: Weak<AgentRuns<ClaudeSessionParts>>,
    bindings: Arc<dyn RuntimeBindingWriter>,
    ports: Arc<DriverPorts>,
}

impl ClaudeAccountLegs {
    /// The legs over the shared services, starting their kept processes through `launcher`,
    /// handing `own_setup` to each account's home at the daemon's start and noting each
    /// limits read's models in `usage_probe_models`; the sessions a switch moves are attached once
    /// the driver composes them. They hold handles and do no I/O.
    pub(crate) fn new(
        services: &DriverServices,
        launcher: Arc<ClaudeProcessLauncher>,
        usage_probe_models: Arc<ClaudeUsageProbeModels>,
        own_setup: Arc<ClaudeOwnSetup>,
        agents: Weak<AgentRuns<ClaudeSessionParts>>,
    ) -> Self {
        Self {
            sources: ClaudeAccountProcessSources(helper_mode_services_over(services)),
            pool: Arc::clone(&services.pool),
            finished_sign_ins: Arc::default(),
            launcher,
            own_setup,
            usage_probe_models,
            sessions: OnceLock::new(),
            agents,
            bindings: Arc::clone(&services.runtime_bindings),
            ports: Arc::clone(&services.ports),
        }
    }

    /// Attaches the sessions a switch moves, once the driver has composed them; a second attach
    /// is ignored, since a driver composes its sessions once.
    pub(crate) fn attach_sessions(&self, sessions: Weak<ClaudeSessionEstablishment>) {
        drop(self.sessions.set(sessions));
    }
}

impl ProviderAccountLegs for ClaudeAccountLegs {
    fn sign_out_home<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        progress: &'call mut ProviderSignOutProgress,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        async move {
            let guest = self.account_guest().await?;
            if let Some(guest) = &guest {
                guest
                    .check_account_home(&self.sources.0.spawner, &DESCRIPTOR, &provider_account_id)
                    .await?;
            }
            self.sources.sign_out(guest, &folders, progress).await
        }
        .boxed()
    }

    fn forget_account(
        &self,
        account: &ProviderAccountId,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.release_account(account, Some(DESCRIPTOR.provider_id()))
    }

    fn remove_sign_in_move_leftovers<'call>(
        &'call self,
        registry: &'call ProviderAccountRegistry,
    ) -> BoxFuture<'call, Result<Vec<io::Error>, DriverError>> {
        async move {
            sign_in_move::remove_claude_sign_in_move_leftovers(registry)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))
        }
        .boxed()
    }

    fn observe_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderObserveLegs>> {
        Some(self)
    }

    fn memory_import_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderMemoryImportLegs>> {
        Some(self)
    }

    fn switch_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderSwitchLegs>> {
        Some(self)
    }

    fn window_turn_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderWindowTurnLegs>> {
        Some(self)
    }

    fn token_limits_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderTokenLimitsLegs>> {
        Some(self)
    }

    fn sign_in_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderSignInLegs>> {
        Some(self)
    }

    fn token_status_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderTokenStatusLegs>> {
        Some(self)
    }

    fn home_setup_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderHomeSetupLegs>> {
        Some(self)
    }
}

impl ProviderHomeSetupLegs for ClaudeAccountLegs {
    // The person's own setup handed to the home, its config folder, which the watch then keeps
    // handing over.
    fn set_up_home<'call>(
        &'call self,
        account: &'call RegisteredAccount,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        async move {
            self.own_setup
                .hand_over(account)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))
        }
        .boxed()
    }

    fn sync_project_trust<'call>(
        &'call self,
        account: &'call RegisteredAccount,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        async move {
            self.own_setup
                .sync_project_trust(account)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))
        }
        .boxed()
    }
}

impl ProviderMemoryImportLegs for ClaudeAccountLegs {
    fn memory_import_stores(
        &self,
        guest: Option<&Arc<GuestHome>>,
    ) -> io::Result<Vec<MemoryImportStore>> {
        Ok(memory::claude_memory_import_stores(
            self,
            guest.map(Arc::as_ref),
        ))
    }
}

impl ProviderSignInLegs for ClaudeAccountLegs {
    fn start_sign_in<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        home: CredentialHome,
        arm: ProviderSignInArm,
        start: &'call mut ProviderSignInStart,
    ) -> BoxFuture<'call, Result<ProviderSignInHandle, DriverError>> {
        sign_in::start_claude_sign_in(self, provider_account_id, home, arm, start).boxed()
    }

    fn finish_sign_in(
        &self,
        provider_account_id: ProviderAccountId,
        home: Option<CredentialHome>,
    ) -> BoxFuture<'_, Result<Option<ProviderSignInObservation>, DriverError>> {
        sign_in::finish_claude_sign_in(self, provider_account_id, home).boxed()
    }
}

impl ProviderTokenStatusLegs for ClaudeAccountLegs {
    fn read_token_status<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
        folders: &'call ProviderAccountFolders,
        token: &'call SecretString,
    ) -> BoxFuture<'call, Result<Option<ProviderAuthMode>, DriverError>> {
        token_status::read_claude_token_status(self, provider_account_id, folders, token).boxed()
    }

    // The new token is read from where it is sealed at each start, so it is never handed here.
    fn hand_resupplied_token<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
        _folders: &'call ProviderAccountFolders,
        _token: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        let relaunched = token_resupply::relaunch_on_resupplied_token(self, provider_account_id);
        async move { relaunched }.boxed()
    }
}

impl ProviderSwitchLegs for ClaudeAccountLegs {
    fn move_sessions(
        &self,
        to: ProviderAccountId,
        sessions: Vec<SessionToMove>,
        // Each session moves on its own process, so every move is named.
        _actor: DeviceId,
        accepted: SwitchMovesAccepted,
        report: SessionMoveReport,
    ) -> BoxFuture<'_, ()> {
        switch::move_claude_sessions(self, to, sessions, accepted, report).boxed()
    }
}

impl ClaudeAccountLegs {
    /// Clears account caches and known sessions across providers. Only Claude's
    /// own account can have setup copies to withdraw from distribution servers.
    pub(crate) fn release_account(
        &self,
        account: &ProviderAccountId,
        owner: Option<sidekicks_contracts::provider::id::ProviderId>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.usage_probe_models.forget(account);
        let command = sidekicks_std::mutex_lock::lock(&self.finished_sign_ins).remove(account);
        let account = account.clone();
        async move {
            let stopping = self.stop_account_sessions(&account);
            self.own_setup.forget_account(&account).await;
            if let Some(folder) = command.and_then(|login| login.command.temporary) {
                folder.remove().await;
            }
            let forgotten = if owner.is_some_and(|id| id == DESCRIPTOR.provider_id()) {
                crate::spawn::own_setup::distribution::forget_in_distributions(
                    &self.sources.0.spawner,
                    &account,
                )
                .await
            } else {
                Ok(())
            };
            if let Some(stopping) = stopping {
                stopping.await.map_err(crate::lifecycle::internal)?;
            }
            forgotten
        }
        .boxed()
    }

    // A session and each of its independent conversations have separate slots and routes.
    fn establishments(&self) -> Vec<Arc<ClaudeSessionEstablishment>> {
        let mut owners = Vec::new();
        if let Some(lead) = self.sessions.get().and_then(Weak::upgrade) {
            owners.push(lead);
        }
        if let Some(agents) = self.agents.upgrade() {
            owners.extend(
                agents
                    .all_parts()
                    .into_iter()
                    .map(|parts| Arc::clone(&parts.establishment)),
            );
        }
        owners
    }

    fn stop_account_sessions(
        &self,
        account: &ProviderAccountId,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let mut closes = Vec::new();
        for sessions in self.establishments() {
            let services = &sessions.task_services;
            for live in sessions.slots.live_sessions() {
                if live.admitted_provider_account_id() != *account {
                    continue;
                }
                let Some(close) = services.restarts.begin_own_close(&live) else {
                    continue;
                };
                if let Some(stream) = sessions.streams.get(live.session_id) {
                    stream.signal_intended_close();
                }
                // Independent runs reopen through their own admission, never the lead's wake.
                if sessions.sources.agent.is_none()
                    && let Some(resume) = compose_claude_relaunch(&live)
                {
                    services.idle_sleep.keep_for_wake(live.session_id, resume);
                }
                services.restarts.keep_ended_conversation(&live);
                closes.push((close, Arc::clone(&sessions)));
            }
        }
        if closes.is_empty() {
            return None;
        }
        // Finish these closes even if logout times out. Closing input normally can
        // start another turn on the old credential, so terminate each process directly.
        Some(tokio::spawn(async move {
            futures::future::join_all(closes.into_iter().map(|(close, sessions)| async move {
                close
                    .retire_terminated_for_bring_up(&sessions.routes, &sessions.sources.ports)
                    .await;
            }))
            .await;
        }))
    }

    async fn account_guest(&self) -> Result<Option<Arc<GuestHome>>, DriverError> {
        let sources = &self.sources.0;
        preferred_guest(
            &sources.spawner,
            &self.pool,
            &sources.command_search,
            &DESCRIPTOR,
            None,
        )
        .await
    }

    // Keep even a throwaway config and debug file on the provider's own disk.
    async fn read_on_account_store<Answer>(
        &self,
        folders: &ProviderAccountFolders,
        reads_folder: &[&str],
        read: impl AsyncFnOnce(
            &ResolvedProviderExecutable,
            ClaudeProbeFolders,
        ) -> Result<Answer, DriverError>,
    ) -> Result<Answer, DriverError> {
        let guest = self.account_guest().await?;
        let command = self
            .sources
            .resolve_isolated_command(guest, folders, reads_folder)
            .await?;
        command.verify(&self.sources, folders).await?;
        let answer = read(&command.executable, command.selection(folders)?).await;
        let verified = command.verify(&self.sources, folders).await;
        if let Some(folder) = command.temporary {
            folder.remove().await;
        }
        verified?;
        answer
    }
}

impl ClaudeAccountProcessSources {
    // Resolve the provider and settings in the same place. A distribution uses only its own
    // login environment, with the same protected names and account isolation as a native build.
    async fn resolve_build_on(
        &self,
        guest: Option<&Arc<GuestHome>>,
        home: ClaudeProcessHome<'_>,
    ) -> Result<ResolvedProviderExecutable, DriverError> {
        let sources = &self.0;
        let environment = match guest {
            Some(guest) => compose_claude_process_environment(
                ClaudeProcessEnvironmentRequest {
                    session: SessionEnvironment {
                        base: &guest.environment,
                        every_project_rows: &[],
                        project_rows: &[],
                        reserved_names: &sources.reserved_names,
                        rules: PathRules::Posix,
                    },
                    provider_scratch_folder: &guest.scratch,
                    home,
                    deny_env_vars: &[],
                },
                &[],
            )
            .map_err(|error| DriverError::Internal(Box::new(error)))?,
            None => self.environment_sources().compose_on(home, &[], &[], &[])?,
        };
        if let Some(guest) = guest {
            return resolve_guest_build(&sources.spawner, guest, &environment).await;
        }
        resolve_claude_build(&sources.command_search, &sources.home_folder, environment).await
    }

    async fn sign_out(
        &self,
        guest: Option<Arc<GuestHome>>,
        folders: &ProviderAccountFolders,
        progress: &mut ProviderSignOutProgress,
    ) -> Result<(), DriverError> {
        let command = if guest.is_some() {
            self.resolve_isolated_command(guest, folders, &SIGN_IN_FOLDER)
                .await?
        } else {
            let home = ClaudeAccountFolders::from(folders);
            let executable = self
                .resolve_build_on(None, ClaudeProcessHome::Account { folders: &home })
                .await?;
            ClaudeAccountCommand {
                executable,
                temporary: None,
            }
        };
        command.verify(self, folders).await?;
        let answer = sign_out::sign_out_claude_home(self, &command, folders, progress).await;
        let result = answer.and(command.verify(self, folders).await);
        if let Some(folder) = command.temporary {
            if result.is_ok() {
                return folder.try_remove().await;
            }
            folder.remove().await;
        }
        result
    }

    // A probe or login uses its own configuration over the original credential store.
    // Keep the same configuration through login, status and the fallback profile read.
    async fn resolve_isolated_command(
        &self,
        guest: Option<Arc<GuestHome>>,
        folders: &ProviderAccountFolders,
        reads_folder: &[&str],
    ) -> Result<ClaudeAccountCommand, DriverError> {
        let temporary = ReadFolder::create(
            &self.0.data_folder,
            guest.as_deref().map(|home| (home, &self.0.spawner)),
            reads_folder,
        )
        .await?;
        let executable = self
            .resolve_read_build(guest.as_ref(), temporary.path(), folders)
            .await?;
        Ok(ClaudeAccountCommand {
            executable,
            temporary: Some(temporary),
        })
    }

    async fn resolve_read_build(
        &self,
        guest: Option<&Arc<GuestHome>>,
        folder: &Path,
        folders: &ProviderAccountFolders,
    ) -> Result<ResolvedProviderExecutable, DriverError> {
        let store = match guest {
            Some(guest) => {
                let account = home_account(&folders.configuration_folder)
                    .map_err(crate::lifecycle::internal)?;
                guest
                    .check_account_home(&self.0.spawner, &DESCRIPTOR, &account)
                    .await?;
                guest
                    .mounted_path(&self.0.data_folder, &folders.credential_store_folder)
                    .map_err(crate::lifecycle::internal)?
            }
            None => folders.credential_store_folder.clone(),
        };
        self.resolve_build_on(
            guest,
            ClaudeProcessHome::AccountStore {
                folder,
                credential_store_folder: &store.to_string_lossy(),
            },
        )
        .await
    }

    // Both paths use the command's spelling. Only a host settings read translates the home.
    async fn command_folders(
        &self,
        executable: &ResolvedProviderExecutable,
        folders: &ProviderAccountFolders,
    ) -> io::Result<(PathBuf, PathBuf)> {
        let rules = executable
            .guest
            .as_ref()
            .map_or(PathRules::NATIVE, |_| PathRules::Posix);
        let folder = claude_config_folder(&executable.environment, rules)
            .ok_or(io::ErrorKind::InvalidData)?;
        if executable.guest.is_some() || folder != folders.configuration_folder {
            return Ok((folder.clone(), folder));
        }
        let scratch = compose_claude_scratch_folder(
            &self.0.provider_scratch_folder,
            &folders.configuration_folder,
        );
        tokio::fs::create_dir_all(&scratch).await?;
        Ok((folders.configuration_folder.clone(), scratch))
    }

    // What a process on an account's home has its environment composed over, with no
    // environment row.
    fn environment_sources(&self) -> ClaudeEnvironmentSources<'_> {
        ClaudeEnvironmentSources {
            base_environment: self.0.base_environment.snapshot(),
            reserved_names: &self.0.reserved_names,
            provider_scratch_folder: &self.0.provider_scratch_folder,
        }
    }
}

/// The legs over `services`, starting their kept processes through a launcher of their own that
/// reads tokens through `services`' accounts port, noting models in a map of their own and
/// moving the sessions `sessions` brings up.
#[cfg(test)]
pub(crate) fn test_account_legs(
    services: &DriverServices,
    sessions: Weak<ClaudeSessionEstablishment>,
) -> ClaudeAccountLegs {
    let own_setup = Arc::new(ClaudeOwnSetup::new(None, services));
    let legs = ClaudeAccountLegs::new(
        services,
        crate::lifecycle::compose_claude_launcher(services, &own_setup),
        Arc::default(),
        own_setup,
        Weak::new(),
    );
    legs.attach_sessions(sessions);
    legs
}
