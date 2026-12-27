//! Command wrapper and askpass channels opened for a session or one of its reviews.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::SessionProviderEventHook;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_platforms::{PinnedProcess, Spawner};
use sidekicks_provider::command::askpass::command_prompt_environment;
use sidekicks_provider::command::channel::endpoint::{CommandEndpoint, CommandWatch};
use sidekicks_provider::command::channel::follower::CommandChannelFollower;
use sidekicks_provider::command::channel::prefix::{
    Decision, GuestLaunch, HookRead, Origin, PrefixPolicy, ProgramChange, ProgramKey, Programs,
};
use sidekicks_provider::command::channel::records::{LineCapture, follow_channel_records};
use sidekicks_provider::command::channel::{CommandChannel, command_channel_root};
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::command::waiting_checks::InputWaitReader;
use sidekicks_provider::command::wrapper::COMMAND_PROVIDER_VARIABLE;
use sidekicks_provider::driver::command_sandbox::StepCommands;
use sidekicks_provider::driver::mcp_server::status::sandbox_start_failure;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use super::apart_run::ClaudeApartRunCommands;
use super::{ClaudeApartCommand, ClaudeHeldCommand};
use crate::DESCRIPTOR;
use crate::command_shape::CLAUDE_SHELL_PREFIX_COMMAND;
use crate::hooks::command_capture::ClaudeCommandWindows;
use crate::run::routes::ClaudeBoundRun;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{ClaudeFlagSettings, ClaudeSandboxSend};
use crate::session::transport::mcp_status::{ClaudeMcpServerStatus, ClaudeMcpStatusReply};

type Distribution<'a> = Option<(&'a Spawner, &'a GuestHome)>;

/// The command wrapper's and the command askpass's links, absolute, which every session process's
/// commands run under.
#[derive(Clone)]
pub(crate) struct ClaudeCommandPrograms {
    /// The command wrapper's link, Claude Code's shell prefix.
    pub(crate) wrapper_program: PathBuf,
    /// The command askpass's link, which a command's git and ssh ask through.
    pub(crate) askpass_program: PathBuf,
}

/// Each session's current channel and its separate review channels, including where
/// each opens, the programs its commands run under, how a party's place under the provider's
/// process is read, how a command's wait for input is read, the running commands each channel's
/// records reach and how each line's command is paired and captured.
pub(crate) struct ClaudeCommandChannels {
    root: PathBuf,
    programs: ClaudeCommandPrograms,
    caller_processes: Arc<dyn CallerProcessReader>,
    input_waits: Arc<dyn InputWaitReader>,
    /// The running commands every channel's records reach, which find a command's wrapper.
    pub(crate) command_output: Arc<PortRegistration<Arc<RunningCommandSets>>>,
    line_capture: LineCapture,
    sandbox: Option<Arc<dyn StepCommands>>,
    sessions: Mutex<HashMap<SessionId, Arc<ClaudeCommandChannel>>>,
    // Each session's channels apart from its own, while their callers hold them.
    apart: Mutex<HashMap<SessionId, Vec<Weak<ClaudeCommandChannel>>>>,
}

/// A session's command channel as a spawn takes it: the one the session already holds, which a
/// restarted process follows, or one opened for this spawn, which a failed spawn closes.
pub(crate) enum ClaudeSessionChannel {
    /// The session's channel from an earlier spawn.
    Held(Arc<ClaudeCommandChannel>),
    /// A channel opened for this spawn.
    Opened(Arc<ClaudeCommandChannel>),
}

impl ClaudeSessionChannel {
    /// The channel.
    pub(crate) fn channel(&self) -> &Arc<ClaudeCommandChannel> {
        match self {
            Self::Held(channel) | Self::Opened(channel) => channel,
        }
    }
}

impl ClaudeCommandChannels {
    /// Separate watches for an agent whose process and commands can outlive the lead's.
    pub(crate) fn for_agent(&self, line_capture: LineCapture) -> Self {
        Self {
            root: self.root.clone(),
            programs: self.programs.clone(),
            caller_processes: Arc::clone(&self.caller_processes),
            input_waits: Arc::clone(&self.input_waits),
            command_output: Arc::clone(&self.command_output),
            sandbox: self.sandbox.clone(),
            line_capture,
            sessions: Mutex::default(),
            apart: Mutex::default(),
        }
    }

    /// The channels of a daemon whose data folder is `data_folder`, its commands run under
    /// `programs`.
    pub(crate) fn new(
        data_folder: &Path,
        programs: ClaudeCommandPrograms,
        caller_processes: Arc<dyn CallerProcessReader>,
        input_waits: Arc<dyn InputWaitReader>,
        command_output: Arc<PortRegistration<Arc<RunningCommandSets>>>,
        sandbox: Option<Arc<dyn StepCommands>>,
        line_capture: LineCapture,
    ) -> Self {
        Self {
            root: command_channel_root(data_folder),
            programs,
            caller_processes,
            input_waits,
            command_output,
            sandbox,
            line_capture,
            sessions: Mutex::default(),
            apart: Mutex::default(),
        }
    }

    /// Reuse the session's channel or open one before the first process starts. Returns
    /// `None` while running commands are unregistered because no record could reach a row.
    /// Fails if the folder cannot be created or watched, or a path cannot be passed in the
    /// process environment.
    pub(crate) async fn open(
        &self,
        session_id: SessionId,
        distribution: Distribution<'_>,
    ) -> io::Result<Option<ClaudeSessionChannel>> {
        if let Some(channel) = lock(&self.sessions).get(&session_id) {
            return Ok(Some(ClaudeSessionChannel::Held(Arc::clone(channel))));
        }
        let Some(opened) = self.open_channel(session_id, None, distribution).await? else {
            return Ok(None);
        };
        lock(&self.sessions).insert(session_id, Arc::clone(&opened));
        Ok(Some(ClaudeSessionChannel::Opened(opened)))
    }

    /// Opens a private channel for the guest fork. Fails on an open error or missing
    /// command registration. The guest can switch the pinned child before its reply is lost,
    /// so binding a candidate must leave the old channel alone. Dropping the unpublished
    /// watch disconnects the guest owner, which removes its folder.
    pub(crate) async fn open_guest_fork(
        &self,
        session_id: SessionId,
        spawner: &Spawner,
        guest: &GuestHome,
    ) -> io::Result<Arc<ClaudeCommandChannel>> {
        self.open_channel(session_id, None, Some((spawner, guest)))
            .await?
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    /// Publishes the fork's commands on slot installation and propagates a rejected install.
    /// Installing wakes a waiting close, so hold the registry through both changes and never
    /// recreate a removed entry.
    pub(crate) fn install_guest_fork<T, E>(
        &self,
        channel: &Arc<ClaudeCommandChannel>,
        install: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let mut sessions = lock(&self.sessions);
        let installed = install()?;
        if let Some(current) = sessions.get_mut(&channel.session_id) {
            *current = Arc::clone(channel);
            channel.start_following();
        }
        Ok(installed)
    }

    /// A channel of its own for one process of the session `session_id` apart from its own that
    /// runs only `run`, such as a staged review's, whose commands are rows under that run, ending
    /// on its binding; the caller closes it once that process ended. `None` and failures as
    /// [`Self::open`] answers them.
    pub(crate) async fn open_apart(
        &self,
        session_id: SessionId,
        run: ClaudeBoundRun,
        distribution: Distribution<'_>,
    ) -> io::Result<Option<Arc<ClaudeCommandChannel>>> {
        let opened = self
            .open_channel(session_id, Some(run), distribution)
            .await?;
        if let Some(opened) = &opened {
            let mut apart = lock(&self.apart);
            let channels = apart.entry(session_id).or_default();
            channels.retain(|channel| channel.strong_count() > 0);
            channels.push(Arc::downgrade(opened));
        }
        Ok(opened)
    }

    /// The requested command and its process. Concurrent reviews can use the same task id,
    /// so match the start before choosing a process.
    pub(crate) fn apart_command(
        &self,
        session_id: SessionId,
        task_id: &str,
        matches_start: impl Fn(&ClaudeHeldCommand) -> bool,
    ) -> Option<ClaudeApartCommand> {
        let channels: Vec<_> = lock(&self.apart)
            .get(&session_id)?
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        channels
            .iter()
            .filter_map(|channel| channel.apart_run.as_ref())
            .filter_map(|apart_run| apart_run.held_command(task_id))
            .find(|held| matches_start(&held.command))
    }

    // A channel for a process of `session_id`, reading its task frames onto `apart_run` where it
    // runs only that run.
    async fn open_channel(
        &self,
        session_id: SessionId,
        apart_run: Option<ClaudeBoundRun>,
        distribution: Distribution<'_>,
    ) -> io::Result<Option<Arc<ClaudeCommandChannel>>> {
        let Some(sets) = self.command_output.port().cloned() else {
            return Ok(None);
        };
        let name = mint_uuid_v7();
        let (channel, watch) = if let Some((spawner, guest)) = distribution {
            CommandEndpoint::open_guest(
                spawner,
                &guest.place,
                session_id,
                name,
                GuestLaunch::Prefix(DESCRIPTOR.provider_id()),
            )
            .await?
        } else {
            let folder = self
                .root
                .join(session_id.to_string())
                .join(name.to_string());
            let caller_processes = Arc::clone(&self.caller_processes);
            let wrapper = self.programs.wrapper_program.clone();
            let askpass = self.programs.askpass_program.clone();
            // The open makes its folders, a blocking call.
            let channel = Arc::new(
                tokio::task::spawn_blocking(move || {
                    CommandChannel::open_prefix(
                        folder,
                        caller_processes,
                        &wrapper,
                        &askpass,
                        &DESCRIPTOR.provider_id(),
                    )
                })
                .await
                .map_err(io::Error::other)??,
            );
            let watch = match channel.watch().await {
                Ok(watch) => watch,
                Err(error) => {
                    channel.close().await?;
                    return Err(error);
                }
            };
            (CommandEndpoint::from(channel), CommandWatch::from(watch))
        };
        match self.follow_ready(session_id, apart_run, &channel, sets, watch) {
            Ok(opened) => Ok(Some(opened)),
            // A channel that cannot be followed takes its folder with it.
            Err(error) => {
                if let Err(close_error) = channel.close().await {
                    tracing::warn!(
                        %session_id,
                        error = &close_error as &(dyn std::error::Error + 'static),
                        "a command channel that could not be readied left its folder behind"
                    );
                }
                Err(error)
            }
        }
    }

    // The opened `channel` readied for its process: its environment and its watch.
    fn follow_ready(
        &self,
        session_id: SessionId,
        apart_run: Option<ClaudeBoundRun>,
        channel: &CommandEndpoint,
        sets: Arc<RunningCommandSets>,
        watch: CommandWatch,
    ) -> io::Result<Arc<ClaudeCommandChannel>> {
        let mut environment = channel
            .environment()
            .into_iter()
            .map(|(name, value)| Ok((name, environment_text(value)?)))
            .collect::<io::Result<Vec<_>>>()?;
        let (wrapper, askpass) = channel.programs(
            &self.programs.wrapper_program,
            &self.programs.askpass_program,
        );
        environment.extend([
            (
                CLAUDE_SHELL_PREFIX_COMMAND.variable,
                environment_text(wrapper.as_os_str().to_owned())?,
            ),
            (COMMAND_PROVIDER_VARIABLE, DESCRIPTOR.id.to_owned()),
        ]);
        environment.extend(command_prompt_environment(askpass));
        let mut line_capture = self.line_capture.clone();
        let apart_run = apart_run.map(|run| {
            let windows = Arc::new(ClaudeCommandWindows::for_review(
                Arc::clone(&line_capture.capture),
                run.run_id,
            ));
            line_capture.noted_calls = Some(Arc::clone(&windows) as _);
            ClaudeApartRunCommands::new(session_id, run, Arc::clone(&sets), windows)
        });
        Ok(Arc::new(ClaudeCommandChannel {
            session_id,
            channel: channel.clone(),
            sandbox: self.sandbox.clone(),
            environment,
            apart_run,
            sets,
            input_waits: Arc::clone(&self.input_waits),
            line_capture,
            watch: Mutex::new(Some(watch)),
            follower: OnceLock::new(),
            bound_guest: tokio::sync::Mutex::default(),
        }))
    }

    /// Closes the session `session_id`'s channel, once the session ended or its first spawn
    /// failed; nothing for a session that holds none. Fails with the system's error when the
    /// channel's folder cannot be removed.
    pub(crate) async fn close(&self, session_id: SessionId) -> io::Result<()> {
        lock(&self.apart).remove(&session_id);
        let channel = lock(&self.sessions).remove(&session_id);
        match channel {
            Some(channel) => channel.close().await,
            None => Ok(()),
        }
    }
}

/// One session process's command channel, open before the process starts and followed once it
/// runs.
pub(crate) struct ClaudeCommandChannel {
    session_id: SessionId,
    channel: CommandEndpoint,
    sandbox: Option<Arc<dyn StepCommands>>,
    environment: Vec<(&'static str, String)>,
    apart_run: Option<ClaudeApartRunCommands>,
    sets: Arc<RunningCommandSets>,
    input_waits: Arc<dyn InputWaitReader>,
    line_capture: LineCapture,
    watch: Mutex<Option<CommandWatch>>,
    follower: OnceLock<CommandChannelFollower>,
    bound_guest: tokio::sync::Mutex<Option<uuid::Uuid>>,
}

impl ClaudeCommandChannel {
    /// The variables the process's commands carry so they run under the wrapper, which reaches
    /// the channel, and their git and ssh ask through the askpass; the process's settings document
    /// sets them.
    pub(crate) fn environment(&self) -> &[(&'static str, String)] {
        &self.environment
    }

    /// The task frames' reading of a process apart from the session's own, whose commands are rows
    /// under its one run; `None` for the session's own channel, whose stream reads them.
    pub(crate) fn apart_run(&self) -> Option<&ClaudeApartRunCommands> {
        self.apart_run.as_ref()
    }

    /// The provider's process the channel is bound to; `None` before the first follow.
    #[cfg(test)]
    pub(crate) fn bound_process_id(&self) -> Option<u32> {
        self.channel.bound_process_id()
    }

    /// The channel's folder, which the process's sandbox lets its commands write.
    pub(crate) fn folder(&self) -> &Path {
        self.channel.folder()
    }

    /// The folder of the daemon's requests to its parties, which the sandbox keeps read-only.
    pub(crate) fn requests_folder(&self) -> PathBuf {
        self.channel.requests_folder()
    }

    /// The exact static program this owner installed, in its own spelling.
    pub(crate) fn protected_program(&self) -> Option<&str> {
        self.channel.protected_program()?.to_str()
    }

    /// Only the settings actually sent at launch may arm a protected prefix.
    pub(crate) fn prefix_policy(
        &self,
        selected: Option<&str>,
        session: &str,
        permissions: &ClaudeFlagSettings,
    ) -> io::Result<Option<impl FnOnce(ProviderProcessIdentity) -> Arc<dyn PrefixPolicy> + use<>>>
    {
        if self
            .protected_program()
            .is_none_or(|path| selected != Some(path))
        {
            return Ok(None);
        }
        let Some(ClaudeSandboxSend::On(_)) = &permissions.sandbox else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        let driver = self.sandbox.clone().ok_or(io::ErrorKind::NotConnected)?;
        let session = session.to_owned();
        Ok(Some(move |process| {
            Arc::new(LaunchPolicy {
                session,
                process,
                driver,
                programs: Programs::default(),
                hooks: Mutex::default(),
            }) as Arc<dyn PrefixPolicy>
        }))
    }

    /// Bind only prefix decisions during a fork. Until adoption, ordinary command
    /// traffic continues to belong to the predecessor.
    pub(crate) async fn prepare_prefix(
        &self,
        process: &dyn ClaudeProcessChannel,
        policy: Arc<dyn PrefixPolicy>,
    ) -> io::Result<()> {
        if let Some(pin) = process.pinned_process() {
            self.channel.prepare_prefix(pin, policy);
        } else if let Some(key) = process.guest_key() {
            self.channel.prepare_guest_prefix(key, policy).await?;
        } else {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.start_following();
        Ok(())
    }

    /// Withdraw only this process's outstanding server grants before a settings change.
    pub(crate) fn suspend_programs(
        &self,
        process: &dyn ClaudeProcessChannel,
    ) -> Option<ProgramChange> {
        self.channel
            .suspend_programs(process.pinned_process(), process.guest_key())
    }

    /// Close the startup hook exception on the same process and owning machine.
    pub(crate) async fn end_prefix_startup(
        &self,
        process: &dyn ClaudeProcessChannel,
        programs: &Programs,
    ) -> io::Result<()> {
        programs
            .end_startup(&self.channel, process.guest_key())
            .await
    }

    /// Match a hook catalog read to the originating launch and settings revision.
    pub(crate) fn hook_read(&self, process: &dyn ClaudeProcessChannel) -> Option<HookRead> {
        self.channel
            .hook_read(process.pinned_process(), process.guest_key())
    }

    /// A refused prefix and an ordinary crash both reach Claude Code as a
    /// closed connection. Explain only an unambiguous refusal from this process.
    pub(crate) fn explain_program_failures(
        &self,
        process: &dyn ClaudeProcessChannel,
        reply: &mut ClaudeMcpStatusReply,
    ) {
        let Some(rows) = &mut reply.servers else {
            return;
        };
        let failures = self
            .channel
            .program_failures(process.pinned_process(), process.guest_key());
        if failures.is_empty() {
            return;
        }
        let mut unique = HashMap::new();
        for (index, row) in rows.0.iter().enumerate().filter(|(_, row)| row.is_stdio()) {
            let Some((command, arguments)) = row
                .config
                .as_ref()
                .filter(|config| config.complete_args)
                .and_then(|config| config.command.as_deref().zip(config.args.as_ref()))
            else {
                // An unnamed launch could be another copy of any of these programs.
                return;
            };
            let key = ProgramKey::for_argv(
                std::iter::once(command).chain(arguments.iter().map(String::as_str)),
            );
            if let Some(&cause) = failures.get(&key) {
                unique
                    .entry(key)
                    .and_modify(|found| *found = None)
                    .or_insert(Some((index, cause)));
            }
        }
        for (index, cause) in unique.into_values().flatten() {
            let row = &mut rows.0[index];
            if row.status != Some(ClaudeMcpServerStatus::Failed)
                || row.error.as_deref() != Some("Connection closed")
            {
                continue;
            }
            row.error = Some(sandbox_start_failure(match cause {
                io::ErrorKind::PermissionDenied => "Sandbox access wasn’t available",
                io::ErrorKind::TimedOut => "Sandbox setup timed out",
                io::ErrorKind::NotFound => "A required program or folder was missing",
                io::ErrorKind::NotConnected => "The sandbox connection was unavailable",
                io::ErrorKind::Unsupported => "Sandboxed launch isn’t available here",
                _ => "Sandbox setup failed",
            }));
        }
    }

    /// Binds the channel to the pinned provider process and follows its records into
    /// the session's running commands; a later call, for a restarted process, only binds it.
    pub(crate) fn follow(&self, process: PinnedProcess) {
        self.channel.bind(process);
        self.start_following();
    }

    /// Follows only the guest process pinned at launch. Returns any guest binding error.
    pub(crate) async fn follow_guest(&self, key: uuid::Uuid) -> io::Result<()> {
        self.bind_guest(key).await?;
        self.start_following();
        Ok(())
    }

    /// Binds the guest process without publishing records. Fails if the guest cannot
    /// confirm the binding before adoption.
    pub(crate) async fn bind_guest(&self, key: uuid::Uuid) -> io::Result<()> {
        let mut bound = self.bound_guest.lock().await;
        if *bound == Some(key) {
            return Ok(());
        }
        self.channel.bind_guest(key).await?;
        *bound = Some(key);
        Ok(())
    }

    fn start_following(&self) {
        let mut ready_watch = lock(&self.watch);
        let Some(watch) = ready_watch.take() else {
            return;
        };
        let session_id = self.session_id;
        let followed = follow_channel_records(
            session_id,
            self.apart_run().map(ClaudeApartRunCommands::run_id),
            self.channel.clone(),
            watch,
            Arc::clone(&self.sets),
            Arc::clone(&self.input_waits),
            self.line_capture.clone(),
        );
        self.follower.get_or_init(|| {
            let task = tokio::spawn(async move {
                // The watch failing ends the following; the commands' rows keep what the provider
                // reports, without their output, input waits or prompts.
                if let Err(error) = followed.await {
                    tracing::error!(
                        %session_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "a Claude Code process's command channel stopped being followed"
                    );
                }
            });
            CommandChannelFollower::new(self.channel.clone(), Some(task))
        });
        drop(ready_watch);
    }

    /// Stops following and removes the channel, once every process it served ended; a restarted
    /// process of the session follows the same channel instead. Fails with the system's error
    /// when the folder cannot be removed.
    pub(crate) async fn close(&self) -> io::Result<()> {
        drop(lock(&self.watch).take());
        let closed = self
            .follower
            .get_or_init(|| CommandChannelFollower::new(self.channel.clone(), None))
            .close_channel()
            .await;
        // A review can fail during setup, before its one-turn process can end the run.
        if let Some(review) = &self.apart_run {
            review.end();
        }
        closed
    }
}

// `value` as the text a process environment carries.
fn environment_text(value: OsString) -> io::Result<String> {
    value.into_string().map_err(|value| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the path {} is no text", value.to_string_lossy()),
        )
    })
}

struct LaunchPolicy {
    session: String,
    process: ProviderProcessIdentity,
    driver: Arc<dyn StepCommands>,
    programs: Programs,
    hooks: Mutex<Vec<(String, [u8; 32])>>,
}

impl PrefixPolicy for LaunchPolicy {
    fn process(&self) -> ProviderProcessIdentity {
        self.process
    }

    fn decide(&self, origin: Origin) -> Decision {
        match origin {
            Origin::Isolated => return Decision::Native,
            Origin::ProviderInput(input) => {
                if input.session == self.session {
                    if self.programs.starting()
                        && matches!(input.event.as_str(), "SessionStart" | "Setup")
                    {
                        return Decision::StartupHook;
                    }
                    if lock(&self.hooks)
                        .iter()
                        .any(|(event, line)| event == &input.event && line == &input.line)
                    {
                        return Decision::Hook;
                    }
                }
            }
            Origin::Other => {}
        }
        Decision::Protect {
            provider: DESCRIPTOR.provider_id(),
            driver: Arc::clone(&self.driver),
        }
    }

    fn programs(&self) -> &Programs {
        &self.programs
    }

    fn note_hooks(&self, hooks: &[SessionProviderEventHook]) {
        *lock(&self.hooks) = hooks
            .iter()
            .filter(|row| !row.disabled && row.hook_type.as_str() == "command")
            .map(|row| {
                (
                    row.event.as_str().to_owned(),
                    *blake3::hash(row.command_text.as_str().as_bytes()).as_bytes(),
                )
            })
            .collect();
    }
}
