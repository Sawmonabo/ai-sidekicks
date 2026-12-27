//! A session's shells: the session → shell → terminal table and every act on it. Each shell's
//! record holds its control lease, its flow control, its screen copy and its ordered input, and a
//! task per running shell takes its terminal's output and exit.
//!
//! A request naming a shell refuses a session this daemon does not hold `session.notFound` and a
//! shell its session does not have `terminal.notFound`, and a take or a write naming an output
//! subscription that is not the calling connection's own open subscription to that shell is
//! refused `terminal.output.subscriptionNotFound` before the lease reads it. A connection's end
//! releases its bindings on every shell before its subscriptions end, so a hold that ends with it
//! is released as a disconnect. A shell keeps running until it is closed, its program exits or
//! its session is deleted; an exited shell keeps its record and its scrollback. Each shell's screen
//! copy answers what its program asks the terminal, its colors and cell size from the pane holding
//! it, which a change of holder forgets, or else from the console theme the desktop last reported
//! for every shell.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::TerminalOpenRequest;
use sidekicks_contracts::terminal::control::TerminalFlowControlUpdateRequest;
use sidekicks_contracts::terminal::{
    TerminalAction, TerminalAppearanceReportRequest, TerminalColors, TerminalId, TerminalListEntry,
    TerminalListUpdate, TerminalReorderRequest, TerminalResizeRequest, TerminalShellStatus,
    TerminalStartFailure,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_ipc::registry::{HandlerError, TransportId};
use sidekicks_ipc::stream::latest_value::LatestValueOutlet;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::driver::child_records::nonce_search::find_processes_carrying_nonces;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::port::command_capture::CommandCapture;
use sidekicks_provider::port::running_command_publisher::CommandStart;
use sidekicks_provider::run::posture::{SharedShellAccess, ShellPermission};
use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_terminal::{CommandLine, TerminalHandle, Terminals};
use sidekicks_workspace::working_folder::SessionWorkingFolder;
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::command::ShellCommand;
use crate::control_lease::{
    LeaseBroadcast, LeaseReading, ShellConnection, ShellControlLease, ShellLeaseCaller,
};
use crate::input_lookup::ShellInputLookup;
use crate::integration::injection::{ShellMarkNonce, ShellStartupFolders};
use crate::list::ShellListFollowers;
use crate::orphan::guard::OrphanGuard;
use crate::output::screen::{ShellScreenAppearance, cut_title};
use crate::output::stream::ShellOutputEnd;
use crate::record::{ShellOpenKey, ShellRecord, ShellRecordDeps};
use crate::refusals::terminal_not_found;
use crate::resize::{ShellResizeError, ShellSize};
use crate::sandbox::{Sandbox, SandboxOwner};
use crate::start::SHELL_TERMINAL_PROGRAM;
use crate::write::run_command::{CommandShell, ShellRunRequest, ShellRunStart, start_run_command};

pub(crate) mod end;
mod open;
mod output;
pub mod restart;

/// Reads a session's shape and working folder; refuses a session this daemon does not hold
/// `session.notFound`.
pub type ReadSessionWorkingFolder = Arc<
    dyn Fn(SessionId) -> BoxFuture<'static, Result<SessionWorkingFolder, HandlerError>>
        + Send
        + Sync,
>;

/// Reads, at each shell's start, what the shell takes from the machine's settings file.
pub type ReadShellSettings =
    Arc<dyn Fn(SessionId) -> BoxFuture<'static, Result<ShellSettings, HandlerError>> + Send + Sync>;

/// What a session's shell takes from the machine's settings file, read at its start.
pub struct ShellSettings {
    /// Whether `Simplify for a screen reader` is on.
    pub is_screen_reader_mode_on: bool,
    /// The `Every project` rows.
    pub every_project_rows: Vec<EnvironmentRow>,
    /// The session's project's rows.
    pub project_rows: Vec<EnvironmentRow>,
}

/// What the shell table is built from.
pub struct ShellTableDeps {
    /// The daemon's provider transition for a person continuing a conversation.
    pub continue_in_terminal: Option<open::ContinueInTerminal>,
    /// The daemon's terminals.
    pub terminals: Arc<Terminals>,
    /// This machine's own device id, which a run's hold names.
    pub machine_device_id: DeviceId,
    /// This build's release version, which each shell reads as `TERM_PROGRAM_VERSION` and its
    /// terminal answers a program asking its name and version with.
    pub release_version: String,
    /// Appends one change of a shell's holder to its session's event log.
    pub append_control_change: LeaseBroadcast,
    /// Reads a session's shape and working folder.
    pub read_working_folder: ReadSessionWorkingFolder,
    /// Reads what a shell takes from the machine's settings file.
    pub read_shell_settings: ReadShellSettings,
    /// The current login environment.
    pub base_environment: sidekicks_platforms::LoginEnvironment,
    /// The names a person's row may not set.
    pub reserved_names: Arc<ReservedEnvironmentNames>,
    /// The variables each provider reads as the screen-reader switch.
    pub screen_reader_environment_names: Vec<&'static str>,
    /// The folders every shell's start writes its scripts and nonce file in.
    pub startup_folders: ShellStartupFolders,
    /// The capture each agent's command in a shell opens its window on, once registered.
    pub command_capture: Arc<PortRegistration<Arc<dyn CommandCapture>>>,
    /// The daemon's `shell` mode with its arguments.
    pub shell_mode: CommandLine,
    /// The registry of terminal children a crash could leave behind.
    pub orphan_guard: Arc<OrphanGuard>,
    /// The daemon's runtime, which every task a shell starts runs on, so work started from a drop
    /// after the runtime stopped is dropped rather than panicking.
    pub runtime: Handle,
}

/// One session's shells, in tab order, and who follows its list.
struct SessionShells {
    order: Vec<TerminalId>,
    shells: HashMap<TerminalId, Arc<ShellRecord>>,
    /// The opens under way by their key; a retry waits until the first one's sender drops.
    opening: HashMap<ShellOpenKey, watch::Receiver<()>>,
    list: ShellListFollowers,
    /// The deletions of the session under way, each refusing its opens until it settles.
    close_holds: usize,
    /// Changes as each deletion of the session begins, waking the opens a folder hold keeps.
    close_begun: watch::Sender<()>,
}

/// A folder whose shells were closed before its move, holding back the opens begun after it of the
/// sessions working in it until the hold drops.
struct FolderHold {
    /// Where the hold falls among the opens, from the table's one count.
    sequence: u64,
    /// The folder's key, resolved.
    folder_key: PathBuf,
    /// Answers its change once the hold drops.
    released: watch::Receiver<()>,
}

/// The table's state and what it calls out to, shared with every shell's output task.
struct TableShared {
    activity: watch::Sender<()>,
    deps: ShellTableDeps,
    record_deps: Arc<ShellRecordDeps>,
    sessions: Mutex<HashMap<SessionId, SessionShells>>,
    /// The folder holds in force, each taken under the sessions' lock.
    folder_holds: Mutex<Vec<FolderHold>>,
    /// The spawn nonces of ended shells while a process carries one: each is dropped once the scan
    /// at its shell's end or a later folder close finds no carrier, so a process an ended shell
    /// left behind is still ended with its folder.
    ended_nonces: Mutex<HashSet<String>>,
    /// The one count that orders the opens and the folder holds, taken under the sessions' lock.
    sequence: AtomicU64,
}

/// Every session's shells in this daemon.
pub struct ShellTable {
    shared: Arc<TableShared>,
}

/// The result of selecting or opening a shell for an agent command.
pub enum CommandPreparation {
    /// A live shell belonging to this run's authority.
    Ready(Arc<ShellCommand>),
    /// The shell failed before it could accept a command.
    DidNotStart(TerminalStartFailure),
    /// A newly opened shell exited before it could take the command.
    Exited,
}

impl ShellTable {
    /// The table over `deps`, holding no shell.
    pub fn new(deps: ShellTableDeps) -> Self {
        let record_deps = Arc::new(ShellRecordDeps {
            terminals: Arc::clone(&deps.terminals),
            machine_device_id: deps.machine_device_id.clone(),
            terminal_version: format!("{SHELL_TERMINAL_PROGRAM}({})", deps.release_version),
            append_control_change: Arc::clone(&deps.append_control_change),
            console_colors: Arc::new(Mutex::new(None)),
            runtime: deps.runtime.clone(),
        });
        Self {
            shared: Arc::new(TableShared {
                activity: watch::Sender::new(()),
                deps,
                record_deps,
                sessions: Mutex::new(HashMap::new()),
                folder_holds: Mutex::new(Vec::new()),
                ended_nonces: Mutex::new(HashSet::new()),
                sequence: AtomicU64::new(0),
            }),
        }
    }

    /// Live shell roots for a process-tree read. A distribution resolves its own terminal ids
    /// because the host has no process handles for those shells.
    pub fn process_roots(&self, session_id: &SessionId) -> (Vec<TerminalId>, Vec<u32>) {
        let sessions = self.shared.lock_sessions();
        let Some(session) = sessions.get(session_id) else {
            return Default::default();
        };
        let mut terminals = Vec::new();
        let mut roots = Vec::new();
        for (id, shell) in &session.shells {
            if let Some(handle) = shell.handle() {
                if let Some(root) = self.shared.deps.terminals.listener_root(handle) {
                    roots.push(root);
                } else {
                    terminals.push(id.clone());
                }
            }
        }
        (terminals, roots)
    }

    /// Follows a session's shells: `outlet` gets the whole list now and after every change.
    /// Refuses a session this daemon does not hold `session.notFound`. Answers the unfollow.
    pub async fn follow_list(
        &self,
        session_id: SessionId,
        outlet: LatestValueOutlet<TerminalListUpdate>,
    ) -> Result<impl FnOnce() + Send + use<>, HandlerError> {
        (self.shared.deps.read_working_folder)(session_id).await?;
        let (list, id) = {
            let mut sessions = self.shared.lock_sessions();
            let list = self
                .shared
                .session_of(&mut sessions, &session_id)
                .list
                .clone();
            (list.clone(), list.follow(outlet))
        };
        let table = Arc::downgrade(&self.shared);
        Ok(move || {
            list.unfollow(id);
            if let Some(table) = table.upgrade() {
                table.forget_if_idle(&session_id);
            }
        })
    }

    /// Puts the named shells first in the given order; any it does not name keep theirs after.
    /// Refuses a session this daemon does not hold `session.notFound` and a shell the session
    /// does not have `terminal.notFound`, changing nothing.
    pub async fn reorder(&self, request: &TerminalReorderRequest) -> Result<(), HandlerError> {
        let named: Vec<TerminalId> = request.terminal_ids.as_slice().to_vec();
        let missing = {
            let mut sessions = self.shared.lock_sessions();
            match sessions.get_mut(&request.session_id) {
                None => Some(named[0].clone()),
                Some(session) => {
                    let missing = named
                        .iter()
                        .find(|id| {
                            session
                                .shells
                                .get(*id)
                                .is_none_or(|shell| shell.is_removed())
                        })
                        .cloned();
                    if missing.is_none() {
                        let unnamed: Vec<TerminalId> = session
                            .order
                            .iter()
                            .filter(|id| !named.contains(id))
                            .cloned()
                            .collect();
                        session.order = named.into_iter().chain(unnamed).collect();
                        session.list.mark_changed();
                    }
                    missing
                }
            }
        };
        if let Some(missing) = missing {
            return Err(self
                .shared
                .refuse_missing_shell(&request.session_id, &missing)
                .await);
        }
        Ok(())
    }

    /// Read only the approved shell. Neither an absent target nor an incompatible
    /// sandbox authorizes inspecting another entry.
    pub async fn command_entry(
        &self,
        session: SessionId,
        sandbox: Option<SandboxOwner>,
        access: &SharedShellAccess,
    ) -> Result<(TerminalListEntry, bool), HandlerError> {
        let shell = self.selected(session, sandbox, access, TerminalAction::List)?;
        let lease = shell.lease.read_holder().await;
        access.admit(|| ()).ok_or(HandlerError::Canceled)?;
        let entry =
            read_entry(&shell, lease).ok_or_else(|| terminal_not_found(&shell.terminal_id))?;
        let selected = Arc::downgrade(&shell);
        if !access.retain_selection(move || selected.upgrade().is_some_and(|tab| !tab.is_removed()))
        {
            return Err(HandlerError::Canceled);
        }
        Ok((entry, shell.marks.is_reporting()))
    }

    /// Shares only the retained bytes named in the person's answer.
    pub fn command_output(
        &self,
        session: SessionId,
        sandbox: Option<SandboxOwner>,
        access: &SharedShellAccess,
    ) -> Result<String, HandlerError> {
        let shell = self.selected(session, sandbox, access, TerminalAction::Read)?;
        let ShellPermission::Directed { terminal, .. } = access.permission() else {
            return Err(HandlerError::Canceled);
        };
        let choice = terminal.output.clone().ok_or(HandlerError::Canceled)?;
        let text = shell
            .selected_output(&choice)
            .ok_or(HandlerError::Canceled)?;
        let selected = Arc::downgrade(&shell);
        if !access
            .retain_selection(move || selected.upgrade().is_some_and(|tab| tab.retains(&choice)))
        {
            return Err(HandlerError::Canceled);
        }
        access.admit(|| text).ok_or(HandlerError::Canceled)
    }

    fn selected(
        &self,
        session: SessionId,
        sandbox: Option<SandboxOwner>,
        access: &SharedShellAccess,
        action: TerminalAction,
    ) -> Result<Arc<ShellRecord>, HandlerError> {
        let ShellPermission::Directed { terminal, .. } = access.permission() else {
            return Err(HandlerError::Canceled);
        };
        let id = terminal
            .terminal_id
            .as_ref()
            .filter(|_| terminal.action == action)
            .ok_or(HandlerError::Canceled)?;
        access.admit(|| ()).ok_or(HandlerError::Canceled)?;
        self.shared
            .held_shell(&session, id)
            .filter(|shell| !shell.key.is_conversation() && shell.key.sandbox == sandbox)
            .ok_or_else(|| terminal_not_found(id).into())
    }

    /// Finds the named shell or opens exactly one on an explicit request.
    /// A fresh shell gets time to draw its first prompt.
    pub async fn prepare_command(
        &self,
        start: CommandStart,
        running: &Arc<RunningCommandSets>,
        access: SharedShellAccess,
        driver: Arc<dyn ProviderDriver>,
    ) -> Result<CommandPreparation, HandlerError> {
        access.admit(|| ()).ok_or(HandlerError::Canceled)?;
        let session = start.session_id;
        let owner = access
            .is_sandboxed()
            .then(|| (start.run_id, start.binding_id.clone()));
        let ShellPermission::Directed { terminal, command } = access.permission() else {
            return Err(HandlerError::Canceled);
        };
        if command.as_ref() != Some(&start.name) || !access.belongs_to(start.run_id) {
            return Err(HandlerError::Canceled);
        }
        let is_new = terminal.action == TerminalAction::OpenAndRun;
        let terminal = match (&terminal.terminal_id, terminal.action) {
            (Some(id), TerminalAction::Run) => id.clone(),
            (None, TerminalAction::OpenAndRun) => {
                let request = TerminalOpenRequest {
                    ended_on_arrival: None,
                    resume_binding_id: None,
                    session_id: session,
                    client_idempotency_key: ClientUuid::new(mint_uuid_v7().to_string())
                        .expect("a minted UUID"),
                };
                let sandbox = owner.clone().map(|owner| Sandbox {
                    owner,
                    driver,
                    access: access.clone(),
                });
                self.open_for(request, sandbox, Some(&access))
                    .await?
                    .terminal_id
            }
            _ => return Err(HandlerError::Canceled),
        };
        let shell = self.shared.requested_shell(&session, &terminal).await?;
        if shell.key.is_conversation() || shell.key.sandbox != owner {
            return Err(terminal_not_found(&terminal).into());
        }
        if is_new {
            let mut seen = shell.marks.subscribe();
            let mut progress = shell.progress.subscribe();
            tokio::select! {
                () = access.until_lost() => return Err(HandlerError::Canceled),
                _ = seen.wait_for(|marks| marks.prompts > 0) => {}
                _ = progress.wait_for(|state| *state != ShellOutputEnd::Running) => {}
                () = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
            }
        }
        access.admit(|| ()).ok_or(HandlerError::Canceled)?;
        if shell.handle().is_none() {
            if let TerminalShellStatus::DidNotStart { cause } = shell.status() {
                return Ok(CommandPreparation::DidNotStart(cause));
            }
            if is_new {
                return Ok(CommandPreparation::Exited);
            }
            return Err(terminal_not_found(&terminal).into());
        }
        Ok(CommandPreparation::Ready(ShellCommand::new(
            start, &shell, running, access,
        )))
    }

    /// Runs an agent's command in one of the session's shells: takes the shell for the run, opens
    /// the command's capture window before writing the command, and at the command's end closes the
    /// window and hands the shell back. Refuses a session this daemon does not hold
    /// `session.notFound` and a shell the session does not have `terminal.notFound`; answers a
    /// shell that marks no prompts or is not idle at its prompt as such, and fails with the take's
    /// broadcast failure.
    pub async fn run_command(
        &self,
        command: Arc<ShellCommand>,
    ) -> Result<ShellRunStart, HandlerError> {
        let request = ShellRunRequest {
            session_id: command.start.session_id,
            run_id: command.run_id(),
            command_id: command.id().clone(),
            tool_call_id: command.start.tool_call_id.clone(),
            terminal_id: command.terminal_id.clone(),
            command: command.start.name.as_str().to_owned(),
        };
        let shell = self
            .shared
            .requested_shell(&request.session_id, &request.terminal_id)
            .await?;
        if shell.key.is_conversation() {
            return Err(terminal_not_found(&request.terminal_id).into());
        }
        start_run_command(
            CommandShell {
                tracking: Some(command),
                lease: Arc::clone(&shell.lease),
                input: Arc::clone(&shell.input),
                marks: Arc::clone(&shell.marks),
                progress: shell.progress.subscribe(),
            },
            Arc::clone(&self.shared.deps.command_capture),
            &self.shared.deps.runtime,
            request,
        )
        .await
    }

    /// The lease of the shell the caller's output subscription streams, for a take through that
    /// pane. Refuses a session this daemon does not hold `session.notFound`, a shell the session
    /// does not have `terminal.notFound`, and a subscription that is not the calling connection's
    /// own open one to it `terminal.output.subscriptionNotFound`.
    pub async fn lease_for_output_subscription(
        &self,
        session_id: &SessionId,
        terminal_id: &TerminalId,
        caller: &ShellLeaseCaller,
    ) -> Result<Arc<ShellControlLease>, HandlerError> {
        let shell = self.shared.requested_shell(session_id, terminal_id).await?;
        let is_own = shell.streams().contains(&(
            caller.output_subscription_id,
            caller.connection.transport_id,
        ));
        if !is_own {
            return Err(crate::refusals::output_subscription_not_found(
                terminal_id,
                &caller.output_subscription_id,
            )
            .into());
        }
        Ok(Arc::clone(&shell.lease))
    }

    /// The lookup `terminal.write` finds each write's shell input through, refusing a write
    /// naming no shell as [`Self::reorder`] does.
    pub fn input_lookup(&self) -> ShellInputLookup {
        let table = Arc::downgrade(&self.shared);
        Arc::new(move |session_id, terminal_id| {
            let Some(table) = table.upgrade() else {
                let refusal = HandlerError::from(terminal_not_found(terminal_id));
                return Err(futures::future::ready(refusal).boxed());
            };
            match table.held_shell(session_id, terminal_id) {
                Some(shell) => Ok(Arc::clone(&shell.input)),
                None => Err(table.refuse_missing_shell(session_id, terminal_id)),
            }
        })
    }

    /// Sizes a shell from a connection its hold is bound to; answers once the terminal has this
    /// size or a newer one. Refuses a session this daemon does not hold `session.notFound`, a
    /// shell the session does not have `terminal.notFound`, and as the lease does; fails as a
    /// fault when the terminal refused the size.
    pub async fn resize(
        &self,
        request: &TerminalResizeRequest,
        caller: &ShellConnection,
    ) -> Result<(), HandlerError> {
        let shell = self
            .shared
            .requested_shell(&request.session_id, &request.terminal_id)
            .await?;
        let size = ShellSize {
            columns: u16::try_from(request.columns.get()).unwrap_or(u16::MAX),
            rows: u16::try_from(request.rows.get()).unwrap_or(u16::MAX),
        };
        let applied = shell
            .lease
            .admit_from_holding_connection(caller, || shell.resize(size))
            .await?;
        match applied.await {
            Ok(()) | Err(ShellResizeError::Ended) => Ok(()),
            Err(error @ ShellResizeError::Failed(_)) => {
                Err(HandlerError::Internal(Box::new(error)))
            }
        }
    }

    /// Keeps the appearance a shell's program is answered from: the console theme's colors for
    /// every shell, or the colors and cell size of the pane holding one shell, which only a
    /// connection its hold is bound to may report. A pane's report refuses as a resize does.
    pub async fn report_terminal_appearance(
        &self,
        request: TerminalAppearanceReportRequest,
        caller: &ShellConnection,
    ) -> Result<(), HandlerError> {
        match request {
            TerminalAppearanceReportRequest::ClearedPane {
                session_id,
                terminal_id,
            } => {
                self.shared
                    .requested_shell(&session_id, &terminal_id)
                    .await?
                    .forget_output_selection();
                Ok(())
            }
            TerminalAppearanceReportRequest::ConsoleTheme { colors } => {
                *self.shared.lock_console_colors() = Some(Arc::new(colors));
                Ok(())
            }
            TerminalAppearanceReportRequest::HoldingPane {
                session_id,
                terminal_id,
                colors,
                cell_size,
            } => {
                let shell = self
                    .shared
                    .requested_shell(&session_id, &terminal_id)
                    .await?;
                shell
                    .lease
                    .admit_from_holding_connection(caller, || {
                        shell.set_pane_appearance(ShellScreenAppearance {
                            colors: Some(Arc::new(colors)),
                            cell_size: Some(cell_size),
                        });
                    })
                    .await?;
                Ok(())
            }
        }
    }

    /// Records whether a connection has fallen behind on a shell; its streams that missed output
    /// reseed from the scrollback once it caught up. Naming a shell the session does not have, or
    /// one that no longer runs, changes nothing, since the call may race a closing shell; naming
    /// a session this daemon does not hold is refused `session.notFound`.
    pub async fn declare_flow_control(
        &self,
        request: &TerminalFlowControlUpdateRequest,
        transport_id: TransportId,
    ) -> Result<(), HandlerError> {
        match self
            .shared
            .held_shell(&request.session_id, &request.terminal_id)
        {
            Some(shell) => {
                if shell.handle().is_some() {
                    shell.declare_flow_control(transport_id, request.paused);
                }
                Ok(())
            }
            // Only the session's read refuses: a shell gone from a held session is no refusal.
            None => (self.shared.deps.read_working_folder)(request.session_id)
                .await
                .map(|_| ()),
        }
    }

    /// Ends a closed connection's output subscriptions and their bindings on every shell's hold, a
    /// hold ending with its last binding as a disconnect. Called before the connection's
    /// subscriptions end, so their ends find nothing left. Starts each release without waiting on
    /// it; a release that cannot be appended goes to the service log with its connection.
    pub fn release_connection(&self, transport_id: TransportId) {
        for shell in self.shared.every_shell() {
            // Each binding rides an open subscription of its connection, or that subscription's
            // own end is releasing it already.
            if !shell.end_connection_streams(transport_id) {
                continue;
            }
            self.shared.deps.runtime.spawn(async move {
                if let Err(error) = shell.lease.release_connection(transport_id).await {
                    tracing::warn!(
                        terminal = shell.terminal_id.as_str(),
                        transport = transport_id.0,
                        error = &error as &(dyn Error + 'static),
                        "a shell's hold could not be released at its connection's end"
                    );
                }
            });
        }
    }
}

impl TableShared {
    fn lock_sessions(&self) -> MutexGuard<'_, HashMap<SessionId, SessionShells>> {
        self.sessions
            .lock()
            .expect("no panic holds the shell table, since a panic ends the daemon")
    }

    fn lock_folder_holds(&self) -> MutexGuard<'_, Vec<FolderHold>> {
        self.folder_holds
            .lock()
            .expect("no panic holds the folder holds, since a panic ends the daemon")
    }

    fn lock_ended_nonces(&self) -> MutexGuard<'_, HashSet<String>> {
        self.ended_nonces
            .lock()
            .expect("no panic holds the ended shells' nonces, since a panic ends the daemon")
    }

    /// Records `shell`'s end as [`ShellRecord::record_end`] does, keeping its spawn nonce among the
    /// ended shells' for the folder closes to search. The nonce joins them before the record lets
    /// it go, so a close that reads the live shells' nonces before the ended ones misses none.
    fn record_shell_end(
        &self,
        shell: &ShellRecord,
        end: ShellOutputEnd,
        is_removed: bool,
    ) -> (
        Option<TerminalHandle>,
        Option<ShellMarkNonce>,
        Option<String>,
    ) {
        if let Some(spawn_nonce) = shell.spawn_nonce() {
            self.lock_ended_nonces().insert(spawn_nonce);
        }
        shell.record_end(end, is_removed)
    }

    /// Drops the nonces no process carries after a batch of terminals closes, in one scan.
    async fn forget_uncarried_nonces(&self, mut nonces: HashSet<String>) {
        if nonces.is_empty() {
            return;
        }
        let uncarried = tokio::task::spawn_blocking(move || {
            let carried =
                find_processes_carrying_nonces(&nonces.iter().map(String::as_str).collect())?;
            for nonce in carried.values() {
                nonces.remove(nonce);
            }
            Ok::<_, std::io::Error>(nonces)
        })
        .await
        .map_err(std::io::Error::from)
        .flatten();
        match uncarried {
            Ok(nonces) => self
                .lock_ended_nonces()
                .retain(|nonce| !nonces.contains(nonce)),
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "The search for an ended shell's processes ended before it finished, so its \
                 nonce waits for the next folder close."
            ),
        }
    }

    /// The next place in the order of opens and folder holds; taken under the sessions' lock.
    fn next_sequence(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed)
    }

    fn lock_console_colors(&self) -> MutexGuard<'_, Option<Arc<TerminalColors>>> {
        self.record_deps
            .console_colors
            .lock()
            .expect("no panic holds the console colors, since a panic ends the daemon")
    }

    /// The session's shells, made empty when the table holds none of it yet.
    fn session_of<'s>(
        self: &Arc<Self>,
        sessions: &'s mut HashMap<SessionId, SessionShells>,
        session_id: &SessionId,
    ) -> &'s mut SessionShells {
        sessions.entry(*session_id).or_insert_with(|| {
            let table = Arc::downgrade(self);
            let session = *session_id;
            SessionShells {
                order: Vec::new(),
                shells: HashMap::new(),
                opening: HashMap::new(),
                list: ShellListFollowers::new(
                    Arc::new(move || read_list(table.clone(), session).boxed()),
                    self.activity.clone(),
                ),
                close_holds: 0,
                close_begun: watch::channel(()).0,
            }
        })
    }

    /// A session with no shell, no open under way, no one following its list and no deletion
    /// under way holds nothing.
    fn forget_if_idle(&self, session_id: &SessionId) {
        let mut sessions = self.lock_sessions();
        if sessions.get(session_id).is_some_and(|session| {
            session.shells.is_empty()
                && session.opening.is_empty()
                && session.list.follower_count() == 0
                && session.close_holds == 0
        }) {
            sessions.remove(session_id);
        }
    }

    fn held_shell(
        &self,
        session_id: &SessionId,
        terminal_id: &TerminalId,
    ) -> Option<Arc<ShellRecord>> {
        self.lock_sessions()
            .get(session_id)
            .and_then(|session| session.shells.get(terminal_id))
            .filter(|shell| !shell.is_removed())
            .cloned()
    }

    /// The shell a request names, refused as [`Self::refuse_missing_shell`] answers when the table
    /// does not hold it; the session is read only on that miss.
    async fn requested_shell(
        &self,
        session_id: &SessionId,
        terminal_id: &TerminalId,
    ) -> Result<Arc<ShellRecord>, HandlerError> {
        match self.held_shell(session_id, terminal_id) {
            Some(shell) => Ok(shell),
            None => Err(self.refuse_missing_shell(session_id, terminal_id).await),
        }
    }

    /// The refusal of a request naming `terminal_id`, which the table does not hold:
    /// `session.notFound` when the session's read refuses the session, else `terminal.notFound`.
    fn refuse_missing_shell(
        &self,
        session_id: &SessionId,
        terminal_id: &TerminalId,
    ) -> BoxFuture<'static, HandlerError> {
        let session_read = (self.deps.read_working_folder)(*session_id);
        let refusal = terminal_not_found(terminal_id);
        async move {
            match session_read.await {
                Ok(_) => refusal.into(),
                Err(error) => error,
            }
        }
        .boxed()
    }

    fn every_shell(&self) -> Vec<Arc<ShellRecord>> {
        self.lock_sessions()
            .values()
            .flat_map(|session| session.shells.values().cloned())
            .collect()
    }

    fn refresh_list(&self, session_id: &SessionId) {
        if let Some(session) = self.lock_sessions().get(session_id) {
            session.list.mark_changed();
        }
    }
}

/// The session's list in tab order, each holder read once its changes in flight settled; a shell
/// closed while its holder was read is left out, as its close reads the list again.
async fn read_list(table: Weak<TableShared>, session_id: SessionId) -> TerminalListUpdate {
    let shells: Vec<Arc<ShellRecord>> = table
        .upgrade()
        .and_then(|table| {
            table.lock_sessions().get(&session_id).map(|session| {
                session
                    .order
                    .iter()
                    .filter_map(|id| session.shells.get(id).cloned())
                    .collect()
            })
        })
        .unwrap_or_default();
    let mut terminals = Vec::with_capacity(shells.len());
    for shell in shells {
        if let Some(entry) = read_entry(&shell, shell.lease.read_holder().await) {
            terminals.push(entry);
        }
    }
    TerminalListUpdate {
        session_id,
        terminals: UniqueList::new(terminals).expect("a session's shells each appear once"),
    }
}

fn read_entry(
    shell: &ShellRecord,
    LeaseReading {
        holder,
        lease_version,
    }: LeaseReading,
) -> Option<TerminalListEntry> {
    if shell.is_removed() {
        return None;
    }
    let title = shell
        .listener
        .title()
        .and_then(BoundedText::new)
        .or_else(|| BoundedText::new(cut_title(&shell.program_name).to_owned()))
        .expect("a shell's program has a name");
    let title = if shell.key.sandbox.is_some() {
        BoundedText::new(cut_title(&format!("Sandboxed · {}", title.as_str())).to_owned())
            .expect("a prefixed shell title fits the title bound")
    } else {
        title
    };
    Some(TerminalListEntry {
        is_conversation: shell.key.is_conversation().then(Default::default),
        terminal_id: shell.terminal_id.clone(),
        restored_tab_id: shell.restored_tab_id.clone(),
        title,
        status: shell.status(),
        holder,
        lease_version,
        last_command_end: shell.marks.last_command_end(),
        recent_output: shell.recent_output(),
    })
}

/// Writes a failure no caller waits on to the service log.
fn log_failure(shell: &ShellRecord, what: &str, error: &(dyn Error + 'static)) {
    tracing::warn!(
        terminal = shell.terminal_id.as_str(),
        what,
        error,
        "a shell's work failed"
    );
}

#[cfg(test)]
mod tests;
